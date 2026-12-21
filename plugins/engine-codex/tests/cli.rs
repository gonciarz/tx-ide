//! Codex as a plugin program, end to end through the `tx` and `tx-engine-codex` binaries:
//! launch, wired hooks, fork, respawn, missing CLI refusal, and resume without a conversation.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use tx_tests::{Cli, plant_record, state_of};

/// The conversation the wired `SessionStart` reports, as the engine's CLI would.
const CONVERSATION: &str = "11111111-2222-3333-4444-555555555555";
/// The conversation `codex app-server`'s `thread/fork` returns for the fork.
const FORKED_CONVERSATION: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

/// Codex's hooks are config overrides,
/// `hooks.<Event>=[{matcher="",hooks=[{type="command",command="…"}]}]`, the command a JSON
/// string.
fn wired_by_codex(arguments: &[String]) -> String {
    let wired = arguments
        .iter()
        .find_map(|argument| argument.strip_prefix("hooks.SessionStart="))
        .unwrap();
    let command = wired
        .split_once("command=")
        .unwrap()
        .1
        .strip_suffix("}]}]")
        .unwrap();
    serde_json::from_str(command).unwrap()
}

fn codex_home(cli: &Cli) -> PathBuf {
    cli.dir.path().join("codex-home")
}

fn launched_file(cli: &Cli, id: &str) -> PathBuf {
    cli.dir.path().join("launched").join(id)
}

fn fork_request_file(cli: &Cli) -> PathBuf {
    cli.dir.path().join("fork-request.json")
}

fn forked_transcript(cli: &Cli) -> PathBuf {
    cli.dir.path().join(format!("{FORKED_CONVERSATION}.jsonl"))
}

fn worktree_count(repository: &std::path::Path) -> usize {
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

fn tx_with_codex_shim(cli: &Cli, args: &[&str], codex_script: &str) -> std::process::Output {
    let path = cli.shim_path(&[("codex", codex_script)]);
    cli.run(
        args,
        &[
            ("PATH", path.as_str()),
            ("CODEX_HOME", codex_home(cli).to_str().unwrap()),
        ],
        "",
    )
}

fn tx_with_recorder(cli: &Cli, args: &[&str]) -> String {
    let launched = cli.dir.path().join("launched");
    std::fs::create_dir_all(&launched).unwrap();
    let recorder = format!(
        r#"if [ "$1" = "app-server" ]; then
  while IFS= read -r line; do
    case "$line" in
      *'"method":"initialize"'*)
        printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{}}}}' ;;
      *'"method":"thread/fork"'*)
        printf '%s\n' "$line" > '{request}'
        printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"thread":{{"id":"{forked}","path":"{transcript}"}}}}}}' ;;
    esac
  done
  exit 0
fi
printf '%s\0' "$@" > '{launched}/new.'$TX_SESSION_ID
mv '{launched}/new.'$TX_SESSION_ID '{launched}/'$TX_SESSION_ID
exec sleep 600"#,
        launched = launched.display(),
        request = fork_request_file(cli).display(),
        forked = FORKED_CONVERSATION,
        transcript = forked_transcript(cli).display(),
    );
    let output = tx_with_codex_shim(cli, args, &recorder);
    assert!(
        output.status.success(),
        "tx {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn launched_args(cli: &Cli, id: &str) -> Vec<String> {
    let file = launched_file(cli, id);
    assert!(
        cli.wait_for(10, || file.exists()),
        "the CLI of {id} never started"
    );
    std::fs::read_to_string(&file)
        .unwrap()
        .trim_end_matches('\0')
        .split('\0')
        .map(str::to_owned)
        .collect()
}

fn show(cli: &Cli, name: &str) -> Value {
    serde_json::from_str(&cli.ok(&["show", name])).unwrap()
}

fn fire(cli: &Cli, command: &str, id: &str, payload: &Value) {
    let mut shell = Command::new("sh");
    shell.args(["-c", command]);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("TX_") {
            shell.env_remove(name);
        }
    }
    let mut child = shell
        .env_remove("TMUX")
        .envs(tx_tests::directory_environment(&cli.state()))
        .env("TX_TMUX_SOCKET", cli.sock())
        .env("TX_PLUGIN_PATH", cli.plugin_path())
        .env("TX_SESSION_ID", id)
        .env("CODEX_HOME", codex_home(cli))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success(), "{command}");
}

fn path_without(cli: &Cli, program: &str) -> String {
    let path = std::env::var_os("PATH").unwrap();
    let mut kept: Vec<PathBuf> = std::env::split_paths(&path)
        .filter(|directory| !directory.join(program).exists())
        .collect();
    // If `tmux` lived beside `program` (e.g. both in `/opt/homebrew/bin`), keep `tmux` reachable.
    if let Some(tmux) = std::env::split_paths(&path)
        .map(|directory| directory.join("tmux"))
        .find(|candidate| candidate.exists())
        && !kept.iter().any(|directory| directory.join("tmux").exists())
    {
        let tools = cli.dir.path().join(format!("tools-without-{program}"));
        std::fs::create_dir_all(&tools).unwrap();
        let link = tools.join("tmux");
        if !link.exists() {
            std::os::unix::fs::symlink(tmux, &link).unwrap();
        }
        kept.insert(0, tools);
    }
    std::env::join_paths(kept).unwrap().into_string().unwrap()
}

#[test]
fn codex_as_a_plugin_program_lives_through_its_own_hook_entry() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["engine-codex"]);
    let program = cli.bundle_dir("engine-codex").join("bin/tx-engine-codex");
    let repository = cli.repository("repository");
    let data = |name: &str| show(&cli, name)["ext"]["codex"].clone();

    let id = tx_with_recorder(
        &cli,
        &[
            "create",
            "a",
            "--cwd",
            repository.to_str().unwrap(),
            "--engine",
            "codex",
            "--agent",
            "developer",
            "--model",
            "gpt-6.1-sol",
            "--effort",
            "high",
            "--engine-args",
            "--verbose --add-dir '/some where'",
            "--prompt",
            "start",
        ],
    );
    let started = launched_args(&cli, &id);

    // Every hook the engine wired runs the program's own entry, and no other.
    let words = format!("'{}' '--tx-hook'", program.display());
    let wired = wired_by_codex(&started);
    assert_eq!(wired, format!("{words} 'SessionStart' || exit 1"));
    let count = |needle: &str| -> usize {
        started
            .iter()
            .map(|argument| argument.matches(needle).count())
            .sum()
    };
    assert!(count(&words) > 1, "{started:?}");
    assert_eq!(count(&words), count("|| exit 1"), "{started:?}");

    // The wired command works: it moves the agent and records the conversation it reports.
    let transcript = cli.dir.path().join(format!("{CONVERSATION}.jsonl"));
    std::fs::write(&transcript, "{\"type\":\"session_meta\"}\n").unwrap();
    fire(
        &cli,
        &wired,
        &id,
        &json!({"session_id": CONVERSATION, "transcript_path": transcript, "source": "startup"}),
    );
    assert_eq!(state_of(&cli, "a"), "idle");
    assert_eq!(data("a")["conversation_id"], CONVERSATION);

    let fork = tx_with_recorder(&cli, &["fork", "a", "--name", "b", "--prompt", "branch"]);
    let forked_args = launched_args(&cli, &fork);
    assert_eq!(forked_args[0], "resume");
    assert_eq!(forked_args[1], FORKED_CONVERSATION);
    assert_eq!(forked_args.last().map(String::as_str), Some("branch"));
    assert_eq!(data("b")["conversation_id"], FORKED_CONVERSATION);
    assert_eq!(
        data("b")["transcript_path"],
        forked_transcript(&cli).to_str().unwrap()
    );
    let fork_request: Value =
        serde_json::from_str(&std::fs::read_to_string(fork_request_file(&cli)).unwrap()).unwrap();
    assert_eq!(fork_request["method"], "thread/fork");
    assert_eq!(fork_request["params"]["threadId"], CONVERSATION);
    assert_eq!(
        fork_request["params"]["cwd"],
        show(&cli, "b")["working_directory"]
    );
    assert_eq!(fork_request["params"]["sandbox"], "danger-full-access");
    assert_eq!(fork_request["params"]["approvalPolicy"], "never");
    assert_eq!(fork_request["params"]["excludeTurns"], true);
    assert_eq!(fork_request["params"]["model"], "gpt-6.1-sol");

    tx_with_recorder(&cli, &["stop", "a"]);
    std::fs::remove_file(launched_file(&cli, &id)).unwrap();
    tx_with_recorder(&cli, &["respawn", "a"]);
    launched_args(&cli, &id);
}

#[test]
fn codex_fork_failure_rolls_back_cleanly() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["engine-codex"]);
    let repository = cli.repository("repository");

    let id = tx_with_recorder(
        &cli,
        &[
            "create",
            "a",
            "--cwd",
            repository.to_str().unwrap(),
            "--engine",
            "codex",
            "--prompt",
            "start",
        ],
    );
    let wired = wired_by_codex(&launched_args(&cli, &id));
    let transcript = cli.dir.path().join(format!("{CONVERSATION}.jsonl"));
    std::fs::write(&transcript, "{\"type\":\"session_meta\"}\n").unwrap();
    fire(
        &cli,
        &wired,
        &id,
        &json!({"session_id": CONVERSATION, "transcript_path": transcript, "source": "startup"}),
    );

    let rpc_error_shim = r#"if [ "$1" = "app-server" ]; then
  while IFS= read -r line; do
    case "$line" in
      *'"method":"initialize"'*)
        printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{}}' ;;
      *'"method":"thread/fork"'*)
        printf '%s\n' '{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":"no rollout found for thread id"}}' ;;
    esac
  done
  exit 0
fi
exec sleep 600"#;
    let failed = tx_with_codex_shim(
        &cli,
        &["fork", "a", "--name", "b", "--prompt", "branch"],
        rpc_error_shim,
    );
    assert_eq!(failed.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("no rollout found for thread id"),
        "{stderr}"
    );
    assert_eq!(
        worktree_count(&repository),
        2,
        "failed fork left a worktree behind"
    );
    assert_eq!(cli.ok(&["ls", "--ended"]), "");
    assert_eq!(cli.tmux_out(&["list-sessions", "-F", "#S"]), "a");

    let crash_shim = r#"if [ "$1" = "app-server" ]; then
  echo "codex app-server crashed" >&2
  exit 1
fi
exec sleep 600"#;
    let crashed = tx_with_codex_shim(
        &cli,
        &["fork", "a", "--name", "b", "--prompt", "branch"],
        crash_shim,
    );
    assert_eq!(crashed.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&crashed.stderr);
    assert!(stderr.contains("codex app-server crashed"), "{stderr}");
    assert_eq!(
        worktree_count(&repository),
        2,
        "crashed fork left a worktree behind"
    );
    assert_eq!(cli.ok(&["ls", "--ended"]), "");
    assert_eq!(cli.tmux_out(&["list-sessions", "-F", "#S"]), "a");
}

#[test]
fn codex_without_its_cli_starts_nothing() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["engine-codex"]);
    let repository = cli.repository("repository");
    let missing = path_without(&cli, "codex");
    let without_cli = |args: &[&str]| -> String {
        let output = cli.run(
            args,
            &[
                ("PATH", missing.as_str()),
                ("CODEX_HOME", codex_home(&cli).to_str().unwrap()),
            ],
            "",
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "tx {args:?}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    let not_found = "tx: engine codex: program \"codex\" not found on PATH\n";
    let records = || -> Vec<String> {
        cli.ok(&["ls", "--ended"])
            .lines()
            .map(|row| row.split('\t').next().unwrap().to_owned())
            .collect()
    };
    let worktrees = || -> usize {
        let output = Command::new("git")
            .args(["worktree", "list", "--porcelain"])
            .current_dir(&repository)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count()
    };
    let create = [
        "create",
        "x",
        "--cwd",
        repository.to_str().unwrap(),
        "--engine",
        "codex",
        "--prompt",
        "start",
    ];

    assert_eq!(without_cli(&create), not_found);
    assert!(records().is_empty());
    assert_eq!(worktrees(), 1, "a worktree was left behind");
    assert_eq!(cli.tmux_out(&["list-sessions", "-F", "#S"]), "");
    let engines = String::from_utf8_lossy(
        &cli.run(&["engines"], &[("PATH", missing.as_str())], "")
            .stdout,
    )
    .into_owned();
    assert!(
        engines.lines().any(|line| line == "codex (not installed)"),
        "{engines}"
    );

    // The CLI installed, a `command` that is not there is what is refused.
    let path = cli.shim_path(&[("codex", "exec sleep 600")]);
    let mut with_command = create.to_vec();
    with_command.extend(["--option", "command=/no/such/wrapper"]);
    let output = cli.run(&with_command, &[("PATH", path.as_str())], "");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "tx: engine codex: program \"/no/such/wrapper\" not found on PATH\n"
    );
    assert!(records().is_empty());

    // An agent that ran and recorded its conversation, stopped; then the CLI goes away.
    let id = tx_with_recorder(
        &cli,
        &[
            "create",
            "a",
            "--cwd",
            repository.to_str().unwrap(),
            "--engine",
            "codex",
            "--prompt",
            "start",
        ],
    );
    let wired = wired_by_codex(&launched_args(&cli, &id));
    let transcript = cli.dir.path().join(format!("{CONVERSATION}.jsonl"));
    std::fs::write(&transcript, "{\"type\":\"session_meta\"}\n").unwrap();
    fire(
        &cli,
        &wired,
        &id,
        &json!({"session_id": CONVERSATION, "transcript_path": transcript, "source": "startup"}),
    );
    tx_with_recorder(&cli, &["stop", "a"]);

    assert_eq!(
        without_cli(&["fork", "a", "--name", "b", "--prompt", "branch"]),
        not_found
    );
    assert_eq!(records(), vec![id.clone()]);
    assert_eq!(worktrees(), 2, "the fork left a worktree behind");
    assert_eq!(without_cli(&["respawn", "a"]), not_found);
    assert_eq!(state_of(&cli, "a"), "ended");
    assert_eq!(cli.tmux_out(&["list-sessions", "-F", "#S"]), "");
}

/// An ended Codex record that never got a conversation cannot be resumed: Codex itself refuses it.
#[test]
fn codex_cannot_resume_a_record_without_a_conversation() {
    let cli = Cli::with_plugins(&["engine-codex"]);
    let id = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f2";
    plant_record(&cli, id, "old-codex", "codex");
    cli.write_yaml("plugins:\n  engine-codex: { enabled: false }\n");
    assert_eq!(cli.ok_with_engine_clis(&["engines"]), "");
    assert_eq!(
        cli.fails(&["respawn", "old-codex"], 1),
        "tx: engine codex is not enabled (enabled: )\n"
    );
    // Re-enabled, the engine check passes and the Codex adapter itself answers: this record
    // never got a conversation to resume.
    cli.write_yaml("plugins:\n  engine-codex: { enabled: true }\n");
    assert_eq!(cli.ok_with_engine_clis(&["engines"]), "codex\n");
    let stderr = cli.fails(&["respawn", "old-codex"], 1);
    assert!(stderr.contains("codex cannot resume old-codex"), "{stderr}");
}
