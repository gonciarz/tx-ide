//! Claude as a plugin program, end to end through the `tx` and `tx-engine-claude` binaries:
//! launch, wired hooks, state transitions, fork, respawn, missing CLI refusal, `--disallowedTools`,
//! and default model/effort mapping.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tx_tests::{Cli, cwd_of, state_of};

/// The conversation the wired `SessionStart` reports, as the engine's CLI would.
const CONVERSATION: &str = "11111111-2222-3333-4444-555555555555";

/// Settings of the Claude plugin: they reach a launch only through the plugin's `register`,
/// whichever process runs it.
const CONFIG: &str =
    "plugins:\n  engine-claude:\n    settings:\n      claude_settings: { theme: dark }\n";

/// Answers `claude --version`, and the probe's headless run with its `system/init` event.
const PROBED_CLAUDE: &str = r#"case "$1" in
  --version) echo '2.1.999 (Claude Code)' ;;
  -p) echo '{"type":"system","subtype":"init","tools":["Bash","Read","Task","Write"]}'; exec sleep 60 ;;
  *) exec sleep 600 ;;
esac"#;

/// Claude's hooks are in its `--settings`.
fn wired_by_claude(arguments: &[String]) -> String {
    let at = arguments
        .iter()
        .position(|argument| argument == "--settings")
        .unwrap();
    let settings: Value = serde_json::from_str(&arguments[at + 1]).unwrap();
    settings["hooks"]["SessionStart"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn launched_file(cli: &Cli, id: &str) -> PathBuf {
    cli.dir.path().join("launched").join(id)
}

fn tx_with_recorder(cli: &Cli, args: &[&str]) -> String {
    let launched = cli.dir.path().join("launched");
    std::fs::create_dir_all(&launched).unwrap();
    let recorder = format!(
        "printf '%s\\0' \"$@\" > '{0}/new.'$TX_SESSION_ID\n\
         mv '{0}/new.'$TX_SESSION_ID '{0}/'$TX_SESSION_ID\nexec sleep 600",
        launched.display()
    );
    let path = cli.shim_path(&[("claude", &recorder)]);
    let output = cli.run(args, &[("PATH", path.as_str())], "");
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

/// Runs a wired hook command the way the engine's CLI does: through a shell, the payload on
/// standard input, inside the session `id`.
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
        .env("CLAUDE_CONFIG_DIR", cli.claude_config_dir())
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
    // If `tmux` lived beside `program`, keep `tmux` reachable.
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

fn wait_for_file(path: &Path, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(path)
            && !text.is_empty()
        {
            return text;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    std::fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn claude_as_a_plugin_program_lives_through_its_own_hook_entry() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["engine-claude"]);
    let program = cli
        .bundle_dir("engine-claude")
        .join("bin/tx-engine-claude");
    cli.write_yaml(CONFIG);
    let repository = cli.repository("repository");
    let data = |name: &str| show(&cli, name)["ext"]["claude"].clone();

    let id = tx_with_recorder(
        &cli,
        &[
            "create",
            "a",
            "--cwd",
            repository.to_str().unwrap(),
            "--engine",
            "claude",
            "--agent",
            "developer",
            "--model",
            "sonnet",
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
    let wired = wired_by_claude(&started);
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
    launched_args(&cli, &fork);

    tx_with_recorder(&cli, &["stop", "a"]);
    std::fs::remove_file(launched_file(&cli, &id)).unwrap();
    tx_with_recorder(&cli, &["respawn", "a"]);
    launched_args(&cli, &id);
}

/// `tx create --agent` warns with the launch engine's warnings, and that engine is the one
/// program it starts.
#[test]
fn creating_an_agent_warns_as_its_engine_says_and_starts_that_engine_once() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["engine-claude"]);
    let root = cli.state().join("harness");
    std::fs::create_dir_all(root.join("agents")).unwrap();
    std::fs::write(
        root.join("agents/mine.md"),
        "---\nname: mine\ndescription: test\ntools: Read, Nope\nskills: [pdf]\n---\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("skills/pdf")).unwrap();
    std::fs::write(
        root.join("skills/pdf/SKILL.md"),
        "---\nname: pdf\ndescription: PDFs.\nmetadata:\n  provided-by: claude-bundled\n---\n",
    )
    .unwrap();

    let repository = cli.repository("repository");
    let trace = cli.dir.path().join("trace");
    let path = cli.shim_path(&[("claude", PROBED_CLAUDE)]);
    let output = cli.run(
        &[
            "create",
            "x",
            "--agent",
            "mine",
            "--engine",
            "claude",
            "--cwd",
            repository.to_str().unwrap(),
            "--prompt",
            "hi",
        ],
        &[
            ("PATH", path.as_str()),
            ("TX_PLUGIN_TRACE", trace.to_str().unwrap()),
        ],
        "",
    );
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert_eq!(
        err,
        "tx: warning: bundled skill pdf brings in all bundled skills: pdf, and any others \
         this Claude version ships\n"
    );
    let engines = std::fs::read_to_string(&trace)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("engine\t"))
        .count();
    assert_eq!(engines, 1);
    cli.ok(&["stop", "x"]);
}

#[test]
fn claude_without_its_cli_starts_nothing() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["engine-claude"]);
    let repository = cli.repository("repository");
    let missing = path_without(&cli, "claude");
    let without_cli = |args: &[&str]| -> String {
        let output = cli.run(args, &[("PATH", missing.as_str())], "");
        assert_eq!(
            output.status.code(),
            Some(1),
            "tx {args:?}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    let not_found = "tx: engine claude: program \"claude\" not found on PATH\n";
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
        "claude",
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
        engines.lines().any(|line| line == "claude (not installed)"),
        "{engines}"
    );

    // The CLI installed, a `command` that is not there is what is refused.
    let path = cli.shim_path(&[("claude", "exec sleep 600")]);
    let mut with_command = create.to_vec();
    with_command.extend(["--option", "command=/no/such/wrapper"]);
    let output = cli.run(&with_command, &[("PATH", path.as_str())], "");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "tx: engine claude: program \"/no/such/wrapper\" not found on PATH\n"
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
            "claude",
            "--prompt",
            "start",
        ],
    );
    let wired = wired_by_claude(&launched_args(&cli, &id));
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

fn txi_hook(cli: &Cli, event: &str, id: &str, stdin: &str) -> Output {
    cli.txi(&["hook", event], &[("TX_SESSION_ID", id)], stdin)
}

fn state_log(cli: &Cli) -> Vec<String> {
    std::fs::read_to_string(cli.state().join("log.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["type"] == "state-changed")
        .map(|line| line["msg"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn the_wired_hooks_move_a_claude_session() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["engine-claude"]);
    let cwd = cli.repository("a");
    let argv_file = cli.dir.path().join("argv");
    let path = cli.shim_path(&[(
        "claude",
        &format!(
            "printf '%s\\0' \"$@\" > '{}'\nexec sleep 60",
            argv_file.display()
        ),
    )]);
    let output = cli.run(
        &[
            "create",
            "a",
            "--cwd",
            cwd.to_str().unwrap(),
            "--engine",
            "claude",
            "--prompt",
            "start",
        ],
        &[("PATH", path.as_str())],
        "",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    assert_eq!(show(&cli, "a")["state"], "starting");

    assert!(
        cli.wait_for(10, || argv_file.exists()),
        "claude never started"
    );
    let mut text = String::new();
    cli.wait_for(5, || {
        text = std::fs::read_to_string(&argv_file).unwrap_or_default();
        text.ends_with('\0')
    });
    let argv: Vec<String> = text
        .trim_end_matches('\0')
        .split('\0')
        .map(str::to_owned)
        .collect();
    let command = wired_by_claude(&argv);
    assert_eq!(
        command,
        format!(
            "'{}' '--tx-hook' 'SessionStart' || exit 1",
            cli.bundle_dir("engine-claude")
                .join("bin/tx-engine-claude")
                .display()
        )
    );

    fire(&cli, &command, &id, &json!({"source": "startup"}));
    assert_eq!(show(&cli, "a")["state"], "idle");
    assert_eq!(show(&cli, "a").get("waiting_on"), None);

    assert!(txi_hook(&cli, "UserPromptSubmit", &id, "{}").status.success());
    assert_eq!(show(&cli, "a")["state"], "working");
    assert_eq!(show(&cli, "a").get("waiting_on"), None);
    assert!(
        txi_hook(
            &cli,
            "PermissionRequest",
            &id,
            r#"{"tool_name":"AskUserQuestion","tool_input":{"questions":[]}}"#
        )
        .status
        .success()
    );
    assert_eq!(show(&cli, "a")["state"], "waiting", "stopped on the operator");
    assert_eq!(show(&cli, "a")["waiting_on"], json!({"operator": true}));
    assert!(
        cli.ok(&["ls"])
            .starts_with(&format!("{id}\ta\twaiting · needs you\t")),
        "ls displays waiting · needs you"
    );
    let listing: Value = serde_json::from_str(&cli.ok(&["ls", "--json"])).unwrap();
    assert_eq!(listing[0]["state"], "waiting");
    assert_eq!(listing[0]["waiting_on"], json!({"operator": true}));
    // Six seconds later Claude also notifies; the agent is already waiting on the operator.
    assert!(
        txi_hook(
            &cli,
            "Notification",
            &id,
            r#"{"notification_type":"permission_prompt","message":"Claude needs your permission"}"#
        )
        .status
        .success()
    );
    assert!(txi_hook(&cli, "PostToolUse", &id, "{}").status.success());
    assert_eq!(show(&cli, "a")["state"], "working");
    assert!(txi_hook(&cli, "Stop", &id, "not json").status.success());
    assert_eq!(show(&cli, "a")["state"], "idle");
    assert_eq!(show(&cli, "a").get("waiting_on"), None);

    assert_eq!(
        state_log(&cli),
        [
            "starting → idle",
            "idle → working",
            "working → waiting · needs you",
            "waiting · needs you → working",
            "working → idle"
        ]
    );

    cli.ok(&["stop", "a"]);
    assert_eq!(show(&cli, "a")["state"], "ended");
    assert!(txi_hook(&cli, "UserPromptSubmit", &id, "{}").status.success());
    assert_eq!(show(&cli, "a")["state"], "ended", "a hook after the end is stale");
}

fn has_run(argv: &[String], run: &[&str]) -> bool {
    argv.windows(run.len())
        .any(|window| window.iter().zip(run).all(|(a, b)| a == b))
}

fn argv_path(cli: &Cli) -> String {
    let dir = cli.dir.path().join("argv");
    let staging = cli.dir.path().join("argv.tmp");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&staging).unwrap();
    cli.shim_path(&[(
        "claude",
        &format!(
            "printf '%s\\n' \"$@\" > '{1}/'$$ && mv '{1}/'$$ '{0}/'$$\nexec sleep 60",
            dir.display(),
            staging.display()
        ),
    )])
}

fn argvs(cli: &Cli) -> Vec<Vec<String>> {
    let Ok(entries) = std::fs::read_dir(cli.dir.path().join("argv")) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| {
            std::fs::read_to_string(entry.path())
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        })
        .collect()
}

fn wait_argv(cli: &Cli, mut probe: impl FnMut(&[String]) -> bool) -> Vec<String> {
    let mut found = None;
    let ok = cli.wait_for(10, || {
        found = argvs(cli).into_iter().find(|argv| probe(argv));
        found.is_some()
    });
    assert!(ok, "no matching argv in {:?}", argvs(cli));
    found.unwrap()
}

fn fork_op(cli: &Cli, args: &[&str]) -> Output {
    let path = argv_path(cli);
    let home = cli.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let home = home.to_str().unwrap().to_owned();
    cli.run(
        args,
        &[
            ("PATH", path.as_str()),
            ("HOME", home.as_str()),
            ("CLAUDE_CONFIG_DIR", home.as_str()),
            ("TMUX_PANE", ""),
        ],
        "",
    )
}

fn fork_op_ok(cli: &Cli, args: &[&str]) -> String {
    let output = fork_op(cli, args);
    assert!(
        output.status.success(),
        "tx {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn fork_launches_the_source_conversation_forked_in_a_new_worktree() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["engine-claude"]);
    let cwd = cli.repository("a");
    let path = argv_path(&cli);
    let output = cli.run(
        &[
            "create",
            "a",
            "--cwd",
            cwd.to_str().unwrap(),
            "--engine",
            "claude",
            "--prompt",
            "start",
        ],
        &[("PATH", path.as_str())],
        "",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let source = show(&cli, "a");
    let fork_id = fork_op_ok(&cli, &["fork", "a", "--prompt", "go on"]);
    let fork_id = fork_id.trim();
    let fork = show(&cli, "a-fork");
    assert_eq!(fork["id"], fork_id);
    assert_eq!(fork["parent_id"], id.as_str());
    assert_eq!(fork["engine"], "claude");
    assert_eq!(fork["state"], "starting");
    let fork_cwd = Path::new(fork["working_directory"].as_str().unwrap());
    assert_ne!(
        fork_cwd,
        Path::new(source["working_directory"].as_str().unwrap())
    );
    assert!(fork_cwd.starts_with(cli.worktrees_dir().canonicalize().unwrap()));
    assert!(fork_cwd.join(".git").exists(), "{}", fork_cwd.display());
    assert_eq!(fork["ext"]["claude"]["conversation_id"], fork_id);
    let argv = wait_argv(&cli, |argv| {
        has_run(
            argv,
            &["--resume", &id, "--fork-session", "--session-id", fork_id],
        )
    });
    assert_eq!(argv.last().map(String::as_str), Some("go on"));
    let second = fork_op_ok(&cli, &["fork", "a", "--prompt", "again"]);
    assert_eq!(show(&cli, "a-fork-2")["id"], second.trim());
    let types: Vec<String> = std::fs::read_to_string(cli.state().join("log.jsonl"))
        .unwrap()
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(types, ["created", "forked", "forked"]);
}

#[test]
fn fork_refusals() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["engine-claude"]);
    let missing = fork_op(&cli, &["fork", "nope", "--prompt", "go"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no session \"nope\""));
    assert_eq!(fork_op(&cli, &["fork"]).status.code(), Some(2));
    assert_eq!(fork_op(&cli, &["fork", "p"]).status.code(), Some(2));
}

#[test]
fn claude_passes_disallowed_tools_and_env_across_respawn_and_fork() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["engine-claude"]);
    let repository = cli.repository("w");
    std::fs::write(
        cli.state().join("harness/agents/lean.md"),
        "---\nname: lean\ndescription: d\ntools: Bash, Agent\nroles: [COMMON]\n\
         env: {FROM_DEFINITION: definition, BOTH: definition}\n---\n",
    )
    .unwrap();
    // Each launch adds a line: what it was given, and the tools it may not use.
    let path = cli.shim_path(&[(
        "claude",
        r#"previous=; for word; do [ "$previous" = --disallowedTools ] && denied=$word; previous=$word; done
echo "$FROM_DEFINITION $BOTH $GREETING $denied" >> launches.txt; exec cat"#,
    )]);
    let environment = [("PATH", path.as_str())];
    let created = cli.run(
        &[
            "create",
            "lean-1",
            "--cwd",
            repository.to_str().unwrap(),
            "--prompt",
            "start",
            "--agent",
            "lean",
            "--no-tool",
            "Agent",
            "--env",
            "GREETING=hi",
            "--env",
            "BOTH=agent",
        ],
        &environment,
        "",
    );
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let launches = cwd_of(&cli, "lean-1").join("launches.txt");
    assert_eq!(
        wait_for_file(&launches, Duration::from_secs(5)),
        "definition agent hi Agent\n"
    );
    let shown = show(&cli, "lean-1");
    assert_eq!(
        shown["env"],
        json!([["GREETING", "hi"], ["BOTH", "agent"]])
    );
    assert_eq!(shown["definition"]["disallowed_tools"], json!(["Agent"]));

    cli.ok(&["stop", "lean-1"]);
    std::fs::remove_file(&launches).unwrap();
    let respawned = cli.run(&["respawn", "lean-1"], &environment, "");
    assert!(
        respawned.status.success(),
        "{}",
        String::from_utf8_lossy(&respawned.stderr)
    );
    assert_eq!(
        wait_for_file(&launches, Duration::from_secs(5)),
        "definition agent hi Agent\n"
    );

    let forked = cli.run(&["fork", "lean-1", "--prompt", "branch"], &environment, "");
    assert!(
        forked.status.success(),
        "{}",
        String::from_utf8_lossy(&forked.stderr)
    );
    let fork = show(&cli, "lean-1-fork");
    assert_eq!(fork["env"], shown["env"]);
    assert_eq!(fork["definition"], shown["definition"]);
}

#[test]
fn claude_defaults_and_effort_scale_mapping() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["engine-claude"]);
    let path = cli.fake_claude_path();
    let create = |name: &str, extra: &[&str]| {
        let cwd = cli.repository(name);
        let mut args = vec!["create", name, "--cwd", cwd.to_str().unwrap()];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["--prompt", "start"]);
        let output = cli.run(&args, &[("PATH", path.as_str())], "");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        show(&cli, name)
    };

    let bare = create("bare", &[]);
    assert_eq!(bare["engine"], "claude");
    assert_eq!(bare["roles"], json!([]));
    assert_eq!(bare["definition"]["agent"], "developer");
    assert_eq!(bare["ext"]["claude"]["model"], "claude-opus-5-5");
    assert_eq!(bare["ext"]["claude"]["effort"], "high");

    cli.write_yaml("agent:\n  roles: [COMMON]\n  model: sonnet\n  effort: low\n");
    let filed = create("filed", &[]);
    assert_eq!(filed["roles"], json!(["COMMON"]));
    assert_eq!(filed["ext"]["claude"]["model"], "sonnet");
    assert_eq!(filed["ext"]["claude"]["effort"], "low");

    let flagged = create("flagged", &["--role", "REVIEWER", "--model", "opus"]);
    assert_eq!(flagged["roles"], json!(["REVIEWER"]));
    assert_eq!(flagged["ext"]["claude"]["model"], "opus");
    assert_eq!(flagged["ext"]["claude"]["effort"], "low");

    // A level on the 1-5 scale, from the file or a flag, is stored as the engine's word.
    cli.write_yaml("agent:\n  effort: 4\n");
    let leveled = create("leveled", &[]);
    assert_eq!(leveled["ext"]["claude"]["effort"], "xhigh");
    let level_flag = create("level-flag", &["--effort", "1"]);
    assert_eq!(level_flag["ext"]["claude"]["effort"], "low");
    let level_option = create("level-option", &["--option", "effort=5"]);
    assert_eq!(level_option["ext"]["claude"]["effort"], "max");
}
