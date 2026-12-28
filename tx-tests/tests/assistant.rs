//! The assistant plugin through the binary: `assistant warm`, and the plugin switch.

use tx_tests::{Cli, cwd_of, state_of};

#[test]
fn warm_creates_once_and_reuses() {
    tx_tests::require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    let path = cli.fake_claude_path();
    let env = [("PATH", path.as_str())];
    let first = cli.run(&["assistant", "warm"], &env, "");
    assert_eq!(
        first.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&first.stdout), "tx-assistant\n");
    assert_ne!(state_of(&cli, "tx-assistant"), "ended");
    let id = cli.ok(&["ls", "--tag", "tx-system"]);
    assert_eq!(id.lines().count(), 1, "{id:?}");
    let second = cli.run(&["assistant", "warm"], &env, "");
    assert_eq!(second.status.code(), Some(0));
    assert_eq!(cli.ok(&["ls", "--tag", "tx-system"]), id);
    let cwd = cwd_of(&cli, "tx-assistant");
    assert!(cwd.starts_with(cli.worktrees_dir()), "{cwd:?}");
    assert!(cwd.ends_with("home--tx-assistant"), "{cwd:?}");
    assert!(
        cwd.join(".claude/tx-plugin/skills/tx-sessions").exists(),
        "skills link in the assistant's worktree"
    );
    assert!(
        cwd.join(".claude/tx-plugin/skills/tx-tune").exists(),
        "tx-tune skill link in the assistant's worktree"
    );
    let home = cli.state().join("plugins/assistant/home");
    assert!(home.join(".git").is_dir(), "the assistant's own repository");
    assert!(!home.join(".claude").exists());
}

#[test]
fn warm_respawns_a_vanished_assistant_in_place() {
    tx_tests::require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    let path = cli.fake_claude_path();
    let env = [("PATH", path.as_str())];
    assert_eq!(
        cli.run(&["assistant", "warm"], &env, "").status.code(),
        Some(0)
    );
    let first = cli.ok(&["ls", "--tag", "tx-system"]);
    let first_cwd = cwd_of(&cli, "tx-assistant");
    std::fs::write(first_cwd.join("note.txt"), "keep me\n").unwrap();
    assert!(
        cli.tmux(&["kill-session", "-t", "=tx-assistant"])
            .status
            .success()
    );
    let respawned = cli.run(&["assistant", "warm"], &env, "");
    assert_eq!(
        respawned.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&respawned.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&respawned.stdout), "tx-assistant\n");
    assert_eq!(cli.ok(&["ls", "--tag", "tx-system"]), first);
    assert_ne!(state_of(&cli, "tx-assistant"), "ended");
    assert_eq!(cwd_of(&cli, "tx-assistant"), first_cwd);
    assert_eq!(
        std::fs::read_to_string(first_cwd.join("note.txt")).unwrap(),
        "keep me\n"
    );
}

#[test]
fn two_concurrent_warms_make_one_assistant() {
    tx_tests::require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    let path = cli.fake_claude_path();
    let env = [("PATH", path.as_str())];
    let children: Vec<std::process::Child> = (0..2)
        .map(|_| {
            cli.command(&["assistant", "warm"], &env)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let outputs: Vec<std::process::Output> = children
        .into_iter()
        .map(|child| child.wait_with_output().unwrap())
        .collect();
    for output in &outputs {
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "tx-assistant\n");
    }
    let listed = cli.ok(&["ls", "--tag", "tx-system"]);
    assert_eq!(listed.lines().count(), 1, "{listed:?}");
}

#[test]
fn a_failed_warm_leaves_its_reason_in_the_plugin_dir() {
    tx_tests::require_tmux!();
    let cli = Cli::new();
    let path = cli.fake_claude_path();
    let env = [("PATH", path.as_str())];
    let failure = cli.state().join("plugins/assistant/warm.failed");
    let output = cli.run(&["assistant", "warm"], &env, "");
    assert_eq!(output.status.code(), Some(1));
    let reason = std::fs::read_to_string(&failure).unwrap();
    assert!(
        reason.contains("unknown agent \"tx-assistant\""),
        "{reason:?}"
    );
    cli.ok(&["update"]);
    let output = cli.run(&["assistant", "warm"], &env, "");
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!failure.exists());
}

#[test]
fn a_failed_ask_leaves_its_reason_like_warm() {
    tx_tests::require_tmux!();
    let cli = Cli::new();
    let path = cli.fake_claude_path();
    let env = [("PATH", path.as_str())];
    let failure = cli.state().join("plugins/assistant/warm.failed");
    let output = cli.run(&["assistant", "ask", "hello"], &env, "");
    assert_eq!(output.status.code(), Some(1));
    let reason = std::fs::read_to_string(&failure).unwrap();
    assert!(
        reason.contains("unknown agent \"tx-assistant\""),
        "{reason:?}"
    );
}

#[test]
fn ensure_home_seeds_claude_trust_on_every_warm() {
    tx_tests::require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    let path = cli.fake_claude_path();
    let config_file = cli.claude_config_dir().join(".claude.json");
    std::fs::write(&config_file, r#"{"projects":{}}"#).unwrap();
    let env = [("PATH", path.as_str())];
    let home = cli.state().join("plugins/assistant/home");
    let trusted = || {
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_file).unwrap()).unwrap();
        json["projects"][home.to_str().unwrap()]["hasTrustDialogAccepted"] == true
    };
    for round in ["first", "second"] {
        let output = cli.run(&["assistant", "warm"], &env, "");
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(trusted(), "{round} warm");
        std::fs::write(&config_file, r#"{"projects":{}}"#).unwrap();
        assert!(!trusted());
    }
}

#[test]
fn warm_without_the_roles_installed_fails() {
    tx_tests::require_tmux!();
    let cli = Cli::new();
    let path = cli.fake_claude_path();
    let output = cli.run(&["assistant", "warm"], &[("PATH", &path)], "");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown agent \"tx-assistant\""),
        "{stderr:?}"
    );
    assert!(output.stdout.is_empty());
}

#[test]
fn ask_with_session_delivers_minimal_focus_envelope() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["engine-claude", "assistant"]);
    let assistant_def = cli.state().join("harness/agents/tx-assistant.md");
    std::fs::create_dir_all(assistant_def.parent().unwrap()).unwrap();
    std::fs::write(
        &assistant_def,
        "---\nname: tx-assistant\ndescription: stand-in assistant\ntools: [Read]\n---\nStand-in.\n",
    )
    .unwrap();
    let assistant_repo = cli.repository("assistant-home");
    cli.ok(&[
        "create",
        "tx-assistant",
        "--cwd",
        assistant_repo.to_str().unwrap(),
        "--engine",
        "fake",
        "--agent",
        "tx-assistant",
        "--tag",
        "tx-system",
        "--prompt",
        "start",
    ]);
    cli.create_fake("worker-a");

    cli.ok(&[
        "assistant",
        "ask",
        "--session",
        "worker-a",
        "--",
        "update this session",
    ]);
    let expected = "<from-user session=\"worker-a\">update this session</from-user>";
    let delivered = cli.wait_for(10, || {
        let pane = cli.tmux_out(&[
            "capture-pane",
            "-p",
            "-J",
            "-S",
            "-50",
            "-t",
            "=tx-assistant:",
        ]);
        pane.contains(expected) && !pane.contains("<tx-command-prompt")
    });
    assert!(
        delivered,
        "expected {expected:?} in tx-assistant pane: {}",
        cli.tmux_out(&[
            "capture-pane",
            "-p",
            "-J",
            "-S",
            "-50",
            "-t",
            "=tx-assistant:"
        ])
    );
}

#[test]
fn warm_takes_no_other_subcommand() {
    let cli = Cli::new();
    assert!(
        cli.fails(&["assistant"], 2)
            .starts_with("usage: tx assistant warm")
    );
    assert!(
        cli.fails(&["assistant", "send"], 2)
            .starts_with("usage: tx assistant warm")
    );
}

#[test]
fn disabled_assistant_hides_the_verb() {
    let cli = Cli::new();
    cli.write_yaml("plugins:\n  assistant: { enabled: false }\n");
    cli.fails(&["assistant", "warm"], 2);
    assert!(
        cli.ok(&["plugins"])
            .lines()
            .any(|line| line == "assistant\tdisabled"),
        "{}",
        cli.ok(&["plugins"])
    );
}

/// The one row of `assistant` in `tx plugins --json`.
fn row(cli: &Cli) -> serde_json::Value {
    let rows: serde_json::Value = serde_json::from_str(&cli.ok(&["plugins", "--json"])).unwrap();
    let found: Vec<&serde_json::Value> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["id"] == "assistant")
        .collect();
    assert_eq!(found.len(), 1, "{rows}");
    found[0].clone()
}

/// The `assistant` verb with no arguments (its usage, exit 2), and what `TX_PLUGIN_TRACE` holds
/// after it.
fn traced_usage(cli: &Cli) -> String {
    let trace = cli.dir.path().join("trace");
    let output = cli.run(
        &["assistant"],
        &[("TX_PLUGIN_TRACE", trace.to_str().unwrap())],
        "",
    );
    assert_eq!(output.status.code(), Some(2));
    std::fs::read_to_string(&trace).unwrap_or_default()
}

#[test]
fn the_bundle_is_the_shipped_plugin_and_its_verb_is_its_program() {
    let cli = Cli::new();
    let row = row(&cli);
    assert_eq!(row["origin"], "shipped");
    assert_eq!(row["status"], "active");
    assert_eq!(row["tier"], "ui");
    assert_eq!(row["requires"], serde_json::json!(["engine-claude"]));
    assert_eq!(row["verbs"], serde_json::json!(["assistant"]));
    let help = cli.ok(&["help"]);
    assert_eq!(
        help.lines()
            .filter(|line| line.trim_start().starts_with("assistant "))
            .count(),
        1,
        "{help}"
    );
    let program = tx_tests::shipped().join("assistant/bin/tx-assistant");
    assert_eq!(
        traced_usage(&cli),
        format!("verb\tassistant\t{}\n", program.display()),
        "one plugin program was started: tx became it"
    );
}
