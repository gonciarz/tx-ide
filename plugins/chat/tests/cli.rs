//! The chat plugin through the binary: `chat ls` (the engine's conversation), `doctor
//! --fix-hooks` (the retired global hooks) and prefix+f (`_fork-pane`) over core's built-in
//! `fork`.

use serde_json::{Value, json};
use tx_tests::Cli;

fn show(cli: &Cli, name: &str) -> Value {
    serde_json::from_str(&cli.ok(&["show", name])).unwrap()
}

/// A `claude` that writes its argv one per line to `argv/<pid>`, then stays alive.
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

fn create_claude_agent(cli: &Cli, name: &str) -> String {
    let cwd = cli.repository(name);
    let path = argv_path(cli);
    let output = cli.run(
        &[
            "create",
            name,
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
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// `tx` with the recording shim on PATH and the engines' homes inside the test dir.
fn op(cli: &Cli, args: &[&str], extra: &[(&str, &str)]) -> std::process::Output {
    let path = argv_path(cli);
    let home = cli.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let home = home.to_str().unwrap().to_owned();
    let mut env = vec![
        ("PATH", path.as_str()),
        ("HOME", home.as_str()),
        ("CLAUDE_CONFIG_DIR", home.as_str()),
        ("CODEX_HOME", home.as_str()),
        ("TMUX_PANE", ""),
    ];
    env.extend_from_slice(extra);
    cli.run(args, &env, "")
}

fn records_named(cli: &Cli, name: &str) -> Vec<Value> {
    std::fs::read_dir(cli.state().join("agents"))
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|e| {
            serde_json::from_slice::<Value>(&std::fs::read(e.path().join("agent.json")).ok()?).ok()
        })
        .filter(|record| record["name"] == name)
        .collect()
}

#[test]
fn chat_ls_prints_the_conversation_the_engine_recorded() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["chat", "engine-claude"]);
    let id = create_claude_agent(&cli, "a");
    let transcript = show(&cli, "a")["ext"]["claude"]["transcript_path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        transcript.ends_with(&format!("/{id}.jsonl")),
        "{transcript}"
    );
    assert_eq!(
        cli.ok(&["chat", "ls", "a"]),
        format!("a — conversation {id}\n  transcript {transcript}\n")
    );
    let path = tx_tests::record_path(&cli, &id);
    let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    record["ext"] = json!({"claude": {"model": "sonnet"}});
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    assert_eq!(cli.ok(&["chat", "ls", "a"]), "a — no conversation yet\n");
}

#[test]
fn chat_ls_unknown_session_exits_1() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["chat"]);
    assert!(
        cli.fails(&["chat", "ls", "nope"], 1)
            .contains("chat ls: session 'nope' not found")
    );
    cli.fails(&["chat", "ls"], 2);
    cli.fails(&["chat", "bogus"], 2);
    cli.fails(&["chat", "hooks", "install"], 2);
}

#[test]
fn chat_has_no_hook_subcommand() {
    let cli = Cli::with_plugins(&["chat"]);
    cli.fails(&["chat", "hook", "Stop"], 2);
}

#[test]
fn help_no_longer_lists_the_hook_installers_or_the_mirror() {
    let help = Cli::with_plugins(&["chat"]).ok(&["help"]);
    for gone in ["chat hooks", "history"] {
        assert!(!help.contains(gone), "{gone}: {help}");
    }
    assert!(help.contains("doctor --fix-hooks"), "{help}");
}

#[test]
fn doctor_fix_hooks_removes_only_the_retired_entries_and_is_idempotent() {
    let cli = Cli::with_plugins(&["chat"]);
    let home = cli.dir.path().join("home");
    let claude = home.join(".claude");
    std::fs::create_dir_all(&claude).unwrap();
    let env = [("HOME", home.to_str().unwrap())];
    let block =
        |command: &str| json!({"matcher": "", "hooks": [{"type": "command", "command": command}]});
    let ours = "'/opt/tx' _capture stop || exit 1";
    let settings = claude.join("settings.json");
    std::fs::write(
        &settings,
        json!({"hooks": {"Stop": [block("say done"), block(ours)]}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        claude.join(".tx-chat-managed.json"),
        json!({"version": 1, "backup": null, "added": [{"event": "Stop", "command": ours}]})
            .to_string(),
    )
    .unwrap();
    let first = cli.run(&["doctor", "--fix-hooks"], &env, "");
    assert!(first.status.success(), "{first:?}");
    let read = || -> Value { serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap() };
    assert_eq!(read(), json!({"hooks": {"Stop": [block("say done")]}}));
    assert!(!claude.join(".tx-chat-managed.json").exists());
    let second = cli.run(&["doctor", "--fix-hooks"], &env, "");
    assert!(second.status.success(), "{second:?}");
    assert!(String::from_utf8_lossy(&second.stdout).contains("nothing to do"));
    assert_eq!(read(), json!({"hooks": {"Stop": [block("say done")]}}));
    assert_eq!(cli.run(&["doctor"], &env, "").status.code(), Some(2));
}

#[test]
fn fork_pane_background_half_forks_the_pane_session_and_reports() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["chat", "engine-claude"]);
    let id = create_claude_agent(&cli, "a");
    let pane = tx_tests::pane_id_of(&cli, "a").trim().to_owned();
    let output = op(&cli, &["_fork-pane", &pane, "nosuchclient", "a-f"], &[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("forked a → a-f"),
        "{output:?}"
    );
    let fork = show(&cli, "a-f");
    assert_eq!(fork["parent_id"], id.as_str());
}

#[test]
fn fork_pane_on_an_untracked_session_reports_and_exits_1() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["chat"]);
    cli.create_fake("a");
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "plain"])
            .status
            .success()
    );
    let pane = cli
        .tmux_out(&["display-message", "-p", "-t", "=plain:", "#{pane_id}"])
        .trim()
        .to_owned();
    let output = cli.run(
        &["_fork-pane", &pane, "nosuchclient", "x"],
        &[("TMUX_PANE", "")],
        "",
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("prefix+f: no tx session in this pane"),
        "{output:?}"
    );
    assert!(records_named(&cli, "x").is_empty());
}

#[test]
fn fork_pane_usage_exits_2() {
    let cli = Cli::with_plugins(&["chat"]);
    for args in [
        &["_fork-pane"][..],
        &["_fork-pane", "%0"],
        &["_fork-pane", "%0", "c", "n", "extra"],
    ] {
        let output = cli.run(args, &[], "");
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "usage: tx _fork-pane PANE CLIENT [NAME]\n"
        );
    }
}

/// The one row of `chat` in `tx plugins --json`.
fn plugin_row(cli: &Cli) -> Value {
    let rows: Value = serde_json::from_str(&cli.ok(&["plugins", "--json"])).unwrap();
    let found: Vec<&Value> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["id"] == "chat")
        .collect();
    assert_eq!(found.len(), 1, "{rows}");
    found[0].clone()
}

/// `tx chat ls a` with every plugin program it starts traced: its output, and the trace.
fn traced_chat_ls(cli: &Cli) -> (String, String) {
    let trace = cli.dir.path().join("trace");
    let output = cli.run(
        &["chat", "ls", "a"],
        &[("TX_PLUGIN_TRACE", trace.to_str().unwrap())],
        "",
    );
    assert!(output.status.success());
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        std::fs::read_to_string(&trace).unwrap_or_default(),
    )
}

#[test]
fn the_bundle_is_the_shipped_plugin_and_its_verbs_are_its_program() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["chat"]);
    let bundle = cli.bundle_dir("chat");
    let row = plugin_row(&cli);
    assert_eq!(row["origin"], "shipped");
    assert_eq!(row["directory"], bundle.to_str().unwrap());
    assert_eq!(row["tier"], "core");
    assert_eq!(row["needs"], json!(["fzf"]));
    assert_eq!(row["verbs"], json!(["chat", "doctor", "_fork-pane"]));
    let help = cli.ok(&["help"]);
    for verb in ["chat", "doctor", "_fork-pane"] {
        assert_eq!(
            help.lines()
                .filter(|line| line.starts_with(&format!("  {verb} ")))
                .count(),
            1,
            "{help}"
        );
    }
    cli.create_fake("a");
    let (_, trace) = traced_chat_ls(&cli);
    assert_eq!(
        trace,
        format!("verb\tchat\t{}\n", bundle.join("bin/tx-chat").display()),
        "one plugin program was started: tx became it, and no engine"
    );
}
