//! Real-CLI regression test for Codex forking (#277): runs the locally installed `codex` binary
//! end-to-end through `tx` and `tx-engine-codex` inside an isolated scratch sandbox and an
//! isolated `CODEX_HOME`, talking only to a local loopback mock OpenAI Responses server (100%
//! offline, zero credentials or network calls).
//!
//! Run explicitly when `codex` is installed:
//! `cargo test -p tx-engine-codex --test real_codex_fork -- --ignored`

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tx_tests::{Cli, state_of};

const PARENT_SECRET: &str = "TX-FORK-SECRET-ALPHA-42";
const PARENT_REPLY: &str = "mock-codex-reply-acknowledged";
const FORK_PROMPT: &str = "Repeat the secret from the parent turn";

struct LoopbackMockServer {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
}

impl LoopbackMockServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock server");
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let captured = Arc::clone(&captured);
                std::thread::spawn(move || handle_connection(stream, &captured));
            }
        });
        Self { address, requests }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.address)
    }

    fn post_bodies(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

fn handle_connection(mut stream: TcpStream, requests: &Mutex<Vec<String>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let method = request_line.split_whitespace().next().unwrap_or("");
    let mut content_length: usize = 0;
    let mut chunked = false;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    if method == "GET" {
        let body = r#"{"models":[]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        return;
    }

    let body = if chunked {
        read_chunked(&mut reader)
    } else {
        let mut buffer = vec![0u8; content_length];
        let _ = reader.read_exact(&mut buffer);
        String::from_utf8_lossy(&buffer).into_owned()
    };
    requests.lock().unwrap().push(body);

    let events = [
        (
            "response.created",
            json!({"type": "response.created", "response": {"id": "resp_1", "status": "in_progress"}}),
        ),
        (
            "response.output_item.added",
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "msg_1", "type": "message", "role": "assistant", "status": "in_progress", "content": []}}),
        ),
        (
            "response.output_text.delta",
            json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": PARENT_REPLY}),
        ),
        (
            "response.output_item.done",
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"id": "msg_1", "type": "message", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": PARENT_REPLY}]}}),
        ),
        (
            "response.completed",
            json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed", "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}}}),
        ),
    ];
    let mut payload = String::new();
    for (event_name, event_body) in events {
        payload.push_str(&format!("event: {event_name}\ndata: {event_body}\n\n"));
    }
    let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(payload.as_bytes());
    let _ = stream.flush();
}

fn read_chunked(reader: &mut BufReader<TcpStream>) -> String {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        if reader.read_line(&mut size_line).unwrap_or(0) == 0 {
            break;
        }
        let size = usize::from_str_radix(size_line.trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let mut chunk = vec![0u8; size];
        if reader.read_exact(&mut chunk).is_err() {
            break;
        }
        out.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf);
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn show(cli: &Cli, name: &str) -> Value {
    serde_json::from_str(&cli.ok(&["show", name])).unwrap()
}

fn worktree_count(repository: &Path) -> usize {
    let output = Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(repository)
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.starts_with("worktree "))
        .count()
}

#[test]
#[ignore = "requires local codex CLI"]
fn real_codex_fork_carries_conversation_into_new_worktree_and_fails_loudly_when_missing() {
    tx_tests::require_tmux!();
    let version = Command::new("codex")
        .arg("--version")
        .output()
        .expect("codex CLI must be installed on PATH for this ignored test");
    assert!(version.status.success(), "codex --version failed");

    let server = LoopbackMockServer::start();
    let cli = Cli::with_plugins(&["engine-codex"]);
    let repository = std::fs::canonicalize(cli.repository("repository")).unwrap();
    let codex_home = cli.dir.path().join("codex-home");
    std::fs::create_dir_all(&codex_home).unwrap();
    let codex_home = std::fs::canonicalize(&codex_home).unwrap();
    std::fs::write(
        codex_home.join("auth.json"),
        r#"{"OPENAI_API_KEY": "sk-local-mock"}"#,
    )
    .unwrap();
    // Include a broken `required = true` MCP server to prove `tx fork` disables config.toml MCP
    // servers when invoking `codex app-server --stdio`, and mark the scratch repository trusted so
    // Codex does not pause on its first-time folder-trust prompt.
    std::fs::write(
        codex_home.join("config.toml"),
        format!(
            "model = \"gpt-5.4\"\n\
             model_provider = \"localmock\"\n\
             [model_providers.localmock]\n\
             name = \"Local Mock\"\n\
             base_url = \"{base_url}\"\n\
             env_key = \"OPENAI_API_KEY\"\n\
             wire_api = \"responses\"\n\
             [projects.\"{repository}\"]\n\
             trust_level = \"trusted\"\n\
             [mcp_servers.broken_required]\n\
             command = \"/no/such/mcp-server\"\n\
             required = true\n",
            base_url = server.base_url(),
            repository = repository.display(),
        ),
    )
    .unwrap();

    let codex_home_str = codex_home.to_str().unwrap();
    let codex_home_env_arg = format!("CODEX_HOME={codex_home_str}");
    let environment = [
        ("CODEX_HOME", codex_home_str),
        ("OPENAI_API_KEY", "sk-local-mock"),
    ];

    let created = cli.run(
        &[
            "create",
            "parent",
            "--cwd",
            repository.to_str().unwrap(),
            "--engine",
            "codex",
            "--env",
            &codex_home_env_arg,
            "--env",
            "OPENAI_API_KEY=sk-local-mock",
            "--prompt",
            PARENT_SECRET,
        ],
        &environment,
        "",
    );
    assert!(
        created.status.success(),
        "tx create parent failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );

    // Wait for the real Codex process to complete its initial turn and record its conversation.
    assert!(
        cli.wait_for(15, || {
            let record = show(&cli, "parent");
            record["state"] == "idle"
                && record["ext"]["codex"]["conversation_id"].is_string()
                && !server.post_bodies().is_empty()
        }),
        "parent codex agent never finished its first turn;\nrecord={}\npane={}\nposts={:?}",
        cli.ok(&["show", "parent"]),
        cli.tmux_out(&["capture-pane", "-t", "parent", "-p"]),
        server.post_bodies(),
    );
    let parent_record = show(&cli, "parent");
    let parent_conversation = parent_record["ext"]["codex"]["conversation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let parent_worktree = PathBuf::from(parent_record["working_directory"].as_str().unwrap());

    // Fork the live, running parent Codex session into its own new worktree.
    let forked = cli.run(
        &["fork", "parent", "--name", "child", "--prompt", FORK_PROMPT],
        &environment,
        "",
    );
    assert!(
        forked.status.success(),
        "tx fork failed: {}",
        String::from_utf8_lossy(&forked.stderr)
    );
    let child_record = show(&cli, "child");
    let child_conversation = child_record["ext"]["codex"]["conversation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let child_transcript = PathBuf::from(
        child_record["ext"]["codex"]["transcript_path"]
            .as_str()
            .expect("thread/fork should report rollout transcript_path"),
    );
    let child_worktree = PathBuf::from(child_record["working_directory"].as_str().unwrap());

    assert_ne!(child_conversation, parent_conversation);
    assert_ne!(child_worktree, parent_worktree);
    assert!(child_transcript.is_file(), "forked rollout must exist");

    // Verify the forked rollout points exclusively to the child's worktree.
    let first_line = std::fs::read_to_string(&child_transcript)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_owned();
    let session_meta: Value = serde_json::from_str(&first_line).unwrap();
    assert_eq!(session_meta["type"], "session_meta");
    assert_eq!(session_meta["payload"]["id"], child_conversation);
    assert_eq!(
        session_meta["payload"]["forked_from_id"],
        parent_conversation
    );
    assert_eq!(
        session_meta["payload"]["cwd"],
        child_worktree.to_str().unwrap()
    );
    if let Some(roots) = session_meta["payload"]["runtime_workspace_roots"].as_array() {
        assert_eq!(roots, &[Value::from(child_worktree.to_str().unwrap())]);
    }

    // Wait for the forked Codex TUI (`codex resume`) to submit its prompt and finish the turn.
    assert!(
        cli.wait_for(30, || {
            server.post_bodies().len() >= 2 && state_of(&cli, "child") == "idle"
        }),
        "child codex fork never completed its turn; state={}, posts={}",
        state_of(&cli, "child"),
        server.post_bodies().len()
    );

    // Both parent and child must still be alive in tmux (no 5-second permission crash).
    let live_sessions = cli.tmux_out(&["list-sessions", "-F", "#S"]);
    assert!(
        live_sessions.lines().any(|line| line == "parent")
            && live_sessions.lines().any(|line| line == "child"),
        "expected both parent and child tmux sessions alive, got: {live_sessions:?}"
    );

    // The request Codex sent on the fork's turn must carry the full parent conversation plus the
    // fork prompt.
    let bodies = server.post_bodies();
    let child_request = bodies.last().unwrap();
    assert!(
        child_request.contains(PARENT_SECRET),
        "fork request missing parent prompt: {child_request}"
    );
    assert!(
        child_request.contains(PARENT_REPLY),
        "fork request missing parent assistant reply: {child_request}"
    );
    assert!(
        child_request.contains(FORK_PROMPT),
        "fork request missing fork prompt: {child_request}"
    );

    // Forking a record whose conversation does not exist on disk must fail loudly with zero leaks.
    let ghost_id = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f2";
    let ghost_record_path = tx_tests::plant_record(&cli, ghost_id, "ghost", "codex");
    let mut ghost_record: Value =
        serde_json::from_str(&std::fs::read_to_string(&ghost_record_path).unwrap()).unwrap();
    ghost_record["working_directory"] = Value::from(repository.to_str().unwrap());
    ghost_record["ext"] = json!({
        "codex": {
            "conversation_id": "01900000-0000-7000-8000-000000000001"
        }
    });
    std::fs::write(
        &ghost_record_path,
        serde_json::to_string_pretty(&ghost_record).unwrap(),
    )
    .unwrap();

    let before_worktrees = worktree_count(&repository);
    let failed = cli.run(
        &[
            "fork",
            "ghost",
            "--name",
            "ghost-fork",
            "--prompt",
            "branch",
        ],
        &environment,
        "",
    );
    assert_eq!(failed.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("no rollout found"),
        "expected loud rollout error, got: {stderr}"
    );
    assert_eq!(
        worktree_count(&repository),
        before_worktrees,
        "failed real-CLI fork left a worktree behind"
    );
    assert!(
        !cli.tmux_out(&["list-sessions", "-F", "#S"])
            .lines()
            .any(|line| line == "ghost-fork"),
        "failed real-CLI fork left a tmux session behind"
    );
}
