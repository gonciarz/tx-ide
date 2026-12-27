//! End-to-end over the built `tx` binary and a private tmux server.

mod common_cli;

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common_cli::{Cli, cwd_of};

fn wait_for(path: &Path, timeout: Duration) -> String {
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
fn every_spelling_of_version_prints_the_version_and_the_commit() {
    let cli = Cli::new();
    let version = cli.ok(&["version"]);
    // This test is built with the same environment as the tx it runs.
    let commit = option_env!("TX_BUILD_COMMIT").unwrap_or("unknown");
    assert_eq!(
        version,
        format!("tx {} (commit {commit})\n", env!("CARGO_PKG_VERSION"))
    );
    for spelling in ["--version", "-V"] {
        assert_eq!(cli.ok(&[spelling]), version);
    }
}

#[test]
fn usage_errors_exit_2_without_touching_state() {
    let cli = Cli::new();
    let stderr = cli.fails(&[], 2);
    assert!(
        stderr.contains("missing verb") && stderr.contains("usage: tx"),
        "{stderr}"
    );
    assert!(cli.fails(&["create", "x"], 2).contains("--cwd"));
    assert!(
        cli.fails(&["create", "x", "--cwd", "/"], 2)
            .contains("create needs --prompt T")
    );
    // What cannot be the name of an engine kind is a misuse.
    let stderr = cli.fails(
        &[
            "create", "x", "--cwd", "/", "--engine", "Bad Kind", "--prompt", "go",
        ],
        2,
    );
    assert!(
        stderr.contains("--engine: engine kind \"Bad Kind\" must match [a-z0-9-]{1,31}")
            && stderr.contains("usage: tx"),
        "{stderr}"
    );
    assert!(cli.fails(&["bogus"], 2).contains("bogus"));
    for retired in ["archive", "migrate", "refresh"] {
        assert!(
            cli.fails(&[retired], 2)
                .contains(&format!("unknown verb {retired:?}"))
        );
    }
    // Nothing beyond the harness's stand-in definition and the update stamp.
    assert_eq!(
        std::fs::read_dir(cli.state()).unwrap().count(),
        2,
        "usage errors touched the state dir"
    );
    assert!(cli.ok(&["help"]).starts_with("usage: tx"));
}

#[test]
fn core_errors_exit_1() {
    let cli = Cli::with_fake_engine();
    cli.plugin(
        "engine-beta",
        "api: 1\nid: engine-beta\ndescription: Synthetic second engine.\n\
         engine:\n  kind: beta\n  bin: engine-beta\n",
        &[("engine-beta", "exit 0")],
    );
    let cwd = cli.repository("w");
    let stderr = cli.fails(&["show", "nope"], 1);
    assert_eq!(stderr, "tx: no session \"nope\"\n");
    // The engine's plugin is disabled: its kind has no adapter, so the create is refused.
    cli.write_yaml("plugins:\n  engine-beta: { enabled: false }\n");
    let stderr = cli.fails(
        &[
            "create",
            "a",
            "--cwd",
            cwd.to_str().unwrap(),
            "--engine",
            "beta",
            "--prompt",
            "start",
        ],
        1,
    );
    assert_eq!(stderr, "tx: engine beta is not enabled (enabled: fake)\n");
    // Any name is an engine kind; one no active engine provides fails at launch, with the kinds
    // that are provided, and leaves no record and no worktree.
    for (yaml, engine) in [
        ("", &["--engine", "kodex"][..]),
        ("agent:\n  engine: kodex\n", &[]),
    ] {
        cli.write_yaml(yaml);
        let mut arguments = vec!["create", "b", "--cwd", cwd.to_str().unwrap()];
        arguments.extend_from_slice(engine);
        arguments.extend_from_slice(&["--prompt", "start"]);
        assert_eq!(
            cli.fails(&arguments, 1),
            "tx: engine kodex is not enabled (enabled: beta, fake)\n"
        );
    }
    assert_eq!(cli.ok(&["ls"]), "");
    assert_eq!(cli.ok(&["ls", "--ended"]), "");
    assert!(
        std::fs::read_dir(cli.worktrees_dir())
            .unwrap()
            .next()
            .is_none(),
        "a refused create left a worktree"
    );
}

/// A disabled engine plugin leaves its kind unregistered: `engines` does not list it, a respawn
/// of that kind is refused with the same message, and an existing record still lists and shows.
/// Re-enabled, its kind returns to `engines`.
#[test]
fn a_disabled_engine_plugin_leaves_its_kind_unregistered_but_its_records_listed() {
    let cli = Cli::with_fake_engine();
    cli.plugin(
        "engine-beta",
        "api: 1\nid: engine-beta\ndescription: Synthetic second engine.\n\
         engine:\n  kind: beta\n  bin: engine-beta\n",
        &[("engine-beta", "exit 0")],
    );
    let id = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f2";
    common_cli::plant_record(&cli, id, "old-beta", "beta");
    cli.write_yaml("plugins:\n  engine-beta: { enabled: false }\n");
    assert_eq!(cli.ok(&["engines"]), "fake\n");
    assert!(cli.ok(&["plugins"]).contains("engine-beta\tdisabled"));
    let listed = cli.ok(&["ls", "--ended"]);
    assert!(listed.contains("old-beta"), "{listed}");
    assert!(cli.ok(&["show", "old-beta"]).contains("\"beta\""));
    assert_eq!(
        cli.fails(&["respawn", "old-beta"], 1),
        "tx: engine beta is not enabled (enabled: fake)\n"
    );
    cli.write_yaml("plugins:\n  engine-beta: { enabled: true }\n");
    assert_eq!(cli.ok(&["engines"]), "beta\nfake\n");
}

/// A record naming an engine kind that no installed engine provides (another machine's, or a
/// plugin since removed) is a record like any other: it lists and shows, and cannot be respawned
/// until an engine of that kind is active.
#[test]
fn a_record_of_a_kind_no_engine_provides_lists_and_cannot_be_respawned() {
    let cli = Cli::with_fake_engine();
    let id = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f3";
    common_cli::plant_record(&cli, id, "elsewhere", "kodex");
    let output = cli.run(&["ls", "--ended"], &[], "");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    let listed = String::from_utf8_lossy(&output.stdout);
    assert!(listed.contains("elsewhere"), "{listed}");
    assert!(
        cli.ok(&["show", "elsewhere"])
            .contains("\"engine\": \"kodex\"")
    );
    assert_eq!(
        cli.fails(&["respawn", "elsewhere"], 1),
        "tx: engine kodex is not enabled (enabled: fake)\n"
    );
}

/// A record whose engine is not the name of an engine kind (hand-edited) is skipped: the other
/// records list, stderr names it and why, nothing is deleted.
#[test]
fn records_with_an_invalid_engine_kind_are_skipped_and_named_on_stderr() {
    let cli = Cli::new();
    let id = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f1";
    let path = common_cli::plant_record(&cli, id, "odd", "Bad Kind");
    let output = cli.run(&["ls"], &[], "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    assert!(
        stderr.contains(&format!(
            "skipped record {id}: engine kind \"Bad Kind\" must match [a-z0-9-]{{1,31}}"
        )),
        "{stderr}"
    );
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(
        cli.fails(&["show", "odd"], 1)
            .ends_with("no session \"odd\"\n")
    );
    assert!(path.is_file(), "nothing is deleted");
}

#[test]
fn an_agent_keeps_its_environment_and_its_definitions_across_a_respawn() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let repository = cli.repository("w");
    std::fs::write(
        cli.state().join("harness/agents/lean.md"),
        "---\nname: lean\ndescription: d\ntools: Bash, Agent\nroles: [COMMON]\n\
         env: {FROM_DEFINITION: definition, BOTH: definition}\n---\n",
    )
    .unwrap();
    let created = cli.run(
        &[
            "create",
            "lean-1",
            "--cwd",
            repository.to_str().unwrap(),
            "--engine",
            "fake",
            "--option",
            "mode=capture",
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
        &[],
        "",
    );
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let worktree = cwd_of(&cli, "lean-1");
    let env_file = worktree.join("env.txt");
    let launch_file = worktree.join("launch.json");
    let check_captured = |env_path: &Path, launch_path: &Path, method: &str| {
        let env_text = wait_for(env_path, Duration::from_secs(5));
        let lines: Vec<&str> = env_text.lines().collect();
        assert!(lines.contains(&"FROM_DEFINITION=definition"), "{env_text}");
        assert!(lines.contains(&"BOTH=agent"), "{env_text}");
        assert!(lines.contains(&"GREETING=hi"), "{env_text}");
        let launch: serde_json::Value =
            serde_json::from_str(&wait_for(launch_path, Duration::from_secs(5))).unwrap();
        assert_eq!(launch["method"], method);
        assert_eq!(launch["disallowed_tools"], serde_json::json!(["Agent"]));
    };
    check_captured(&env_file, &launch_file, "start");

    let shown: serde_json::Value = serde_json::from_str(&cli.ok(&["show", "lean-1"])).unwrap();
    assert_eq!(
        shown["env"],
        serde_json::json!([["GREETING", "hi"], ["BOTH", "agent"]])
    );
    assert_eq!(
        shown["definition"]["disallowed_tools"],
        serde_json::json!(["Agent"])
    );

    cli.ok(&["stop", "lean-1"]);
    std::fs::remove_file(&env_file).unwrap();
    std::fs::remove_file(&launch_file).unwrap();
    let respawned = cli.run(&["respawn", "lean-1"], &[], "");
    assert!(
        respawned.status.success(),
        "{}",
        String::from_utf8_lossy(&respawned.stderr)
    );
    check_captured(&env_file, &launch_file, "resume");

    let forked = cli.run(&["fork", "lean-1", "--prompt", "branch"], &[], "");
    assert!(
        forked.status.success(),
        "{}",
        String::from_utf8_lossy(&forked.stderr)
    );
    let fork: serde_json::Value = serde_json::from_str(&cli.ok(&["show", "lean-1-fork"])).unwrap();
    assert_eq!(fork["env"], shown["env"]);
    assert_eq!(fork["definition"], shown["definition"]);
    let fork_worktree = cwd_of(&cli, "lean-1-fork");
    check_captured(
        &fork_worktree.join("env.txt"),
        &fork_worktree.join("launch.json"),
        "fork",
    );
}

#[test]
fn agent_session_round_trip() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let repository = cli.repository("w");
    let output = cli.run(
        &[
            "create",
            "ag-1",
            "--cwd",
            repository.to_str().unwrap(),
            "--tag",
            "t",
            "--env",
            "GREETING=hi",
            "--engine",
            "fake",
            "--option",
            "mode=capture",
            "--prompt",
            "start",
        ],
        &[],
        "",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    assert_eq!(id.len(), 36);
    let cwd = cwd_of(&cli, "ag-1");
    assert_ne!(cwd, repository, "an agent runs in its own worktree");
    let env_text = wait_for(&cwd.join("env.txt"), Duration::from_secs(5));
    assert!(
        env_text.lines().any(|line| line == "GREETING=hi"),
        "{env_text}"
    );

    let ls = cli.ok(&["ls"]);
    let fields: Vec<&str> = ls.trim().split('\t').collect();
    assert_eq!(fields[0], id);
    assert_eq!(fields[1], "ag-1");
    assert_eq!(fields[2], "starting");
    assert_eq!(fields[3], cwd.to_str().unwrap());
    assert_eq!(cli.ok(&["ls", "--tag", "zzz"]), "");
    assert_eq!(cli.ok(&["ls", "--running"]).lines().count(), 1);
    assert_eq!(cli.ok(&["ls", "--ended"]), "");

    let shown: serde_json::Value = serde_json::from_str(&cli.ok(&["show", "ag-1"])).unwrap();
    assert_eq!(shown["id"], id);
    assert_eq!(shown["tags"], serde_json::json!(["t"]));
    assert_eq!(cli.ok(&["show", &id]), cli.ok(&["show", "ag-1"]));

    assert_eq!(
        cli.ok(&["rename", "ag-1", "ag-2"]).trim(),
        format!("{id}\tag-2")
    );
    assert_eq!(
        cli.ok(&["tag", "ag-2", "a", "b"]).trim(),
        format!("{id}\ta,b")
    );
    assert_eq!(
        cli.ok(&["tag", "ag-2"]).trim_end_matches('\n'),
        format!("{id}\t")
    );

    let where_ = cli.ok(&["where", "ag-2"]);
    let fields: Vec<&str> = where_.trim().split('\t').collect();
    assert_eq!(fields[0], cli.sock().to_str().unwrap());
    assert!(
        fields[1].starts_with('$') && fields[2].starts_with('%'),
        "{where_}"
    );

    cli.ok(&["send", "ag-2", "hello", "there;"]);
    cli.ok(&["send", "ag-2", "--", "--flag"]);
    // Inside tx's server, `send` carries the caller's id; elsewhere it does not.
    let fake_tmux = format!("{},0,0", cli.sock().display());
    let output = cli.run(
        &["send", "ag-2", "from me"],
        &[("TMUX", &fake_tmux), ("TX_SESSION_ID", &id)],
        "",
    );
    assert!(output.status.success());
    let output = cli.run(
        &["send", "ag-2", "not me"],
        &[("TMUX", "/tmp/other,0,0"), ("TX_SESSION_ID", &id)],
        "",
    );
    assert!(output.status.success());
    // The operator names where they typed with `--via`; from inside a view the view names it.
    cli.ok(&["send", "--via", "plan.md", "ag-2", "from a buffer"]);
    cli.ok(&[
        "process", "open", "notes", "--kind", "shell", "--", "sleep", "600",
    ]);
    let view_pane = cli.tmux_out(&["display-message", "-p", "-t", "=notes:", "#{pane_id}"]);
    let view_where = cli.ok(&["where", "notes"]);
    let view_fields: Vec<&str> = view_where.trim().split('\t').collect();
    assert_eq!(view_fields[0], cli.sock().to_str().unwrap());
    assert!(view_fields[1].starts_with('$'), "{view_where}");
    assert_eq!(view_fields[2], view_pane);
    let output = cli.run(
        &["send", "--via", "ignored", "ag-2", "from notes"],
        &[("TMUX", &fake_tmux), ("TMUX_PANE", &view_pane)],
        "",
    );
    assert!(output.status.success());
    // An id core does not know is no agent: the view still names the sender.
    let output = cli.run(
        &["send", "ag-2", "unknown id"],
        &[
            ("TMUX", &fake_tmux),
            ("TMUX_PANE", &view_pane),
            ("TX_SESSION_ID", "unknown-id"),
        ],
        "",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Cross-host peer agent messages arrive framed as `<from-agent>`, never `<from-user>`.
    cli.ok(&["send", "--from-agent", "remote-peer", "ag-2", "from remote peer"]);
    let typed = loop {
        let text = wait_for(&cwd.join("input.txt"), Duration::from_secs(5));
        if text.lines().count() >= 8 {
            break text;
        }
    };
    assert_eq!(
        typed,
        "<from-user>hello there;</from-user>\n<from-user>--flag</from-user>\n<from-agent session=\"ag-2\">from me</from-agent>\n<from-user>not me</from-user>\n<from-user session=\"plan.md\">from a buffer</from-user>\n<from-user session=\"notes\">from notes</from-user>\n<from-user session=\"notes\">unknown id</from-user>\n<from-agent session=\"remote-peer\">from remote peer</from-agent>\n"
    );

    assert_eq!(cli.ok(&["stop", "ag-2"]).trim(), format!("{id}\tended"));
    assert!(cli.fails(&["where", "ag-2"], 1).contains("not running"));
    assert!(!cli.tmux(&["has-session", "-t", "=ag-2"]).status.success());
    assert_eq!(cli.ok(&["ls"]), "");
    assert!(
        cli.ok(&["ls", "--ended"])
            .starts_with(&format!("{id}\tag-2\tended\t"))
    );
}

#[test]
fn ls_json_lists_running_agents_with_exactly_six_keys() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    assert_eq!(cli.ok(&["ls", "--json"]).trim(), "[]");
    let live = cli.create("live");
    let stopped = cli.create("stopped");
    cli.ok(&["tag", "live", "scope"]);
    cli.ok(&["stop", "stopped"]);

    let listing: serde_json::Value = serde_json::from_str(&cli.ok(&["ls", "--json"])).unwrap();
    let entries = listing.as_array().unwrap();
    assert_eq!(entries.len(), 1, "a stopped agent is not live: {listing}");
    let entry = entries[0].as_object().unwrap();
    let keys: Vec<&str> = entry.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "id",
            "name",
            "state",
            "waiting_on",
            "working_directory",
            "tags"
        ],
        "exactly the six keys"
    );
    assert_eq!(entry["id"], live.as_str());
    assert_eq!(entry["name"], "live");
    assert!(entry["state"].is_string());
    assert!(
        entry["waiting_on"].is_null(),
        "not waiting on anything: {entry:?}"
    );
    assert_eq!(entry["tags"], serde_json::json!(["scope"]));
    assert_eq!(
        entry["working_directory"],
        cwd_of(&cli, "live").to_str().unwrap()
    );

    let ended: serde_json::Value =
        serde_json::from_str(&cli.ok(&["ls", "--json", "--ended"])).unwrap();
    assert_eq!(ended[0]["id"], stopped.as_str());
}

#[test]
fn an_agent_reaches_its_own_core_through_the_session_environment() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let repository = cli.repository("w");
    // `tx` with relative directory flags, run from the temp dir.
    let relative = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tx"))
            .current_dir(cli.dir.path())
            .args([
                "--config-dir",
                "config",
                "--data-dir",
                "data",
                "--state-dir",
                "state",
                "--cache-dir",
                "cache",
                "--run-dir",
                "run",
            ])
            .args(common_cli::plugin_flags(&cli.plugin_dirs))
            .args(cli.role_flags())
            .args(args)
            .env_remove("TMUX")
            .env_remove("TX_SESSION_ID")
            .env_remove("TX_APPNAME")
            .output()
            .unwrap()
    };
    common_cli::stand_in_definition(&cli.dir.path().join("config"));
    // Relative directory flags still yield absolute paths inside the session environment.
    let rel = relative(&[
        "create",
        "me",
        "--cwd",
        repository.to_str().unwrap(),
        "--engine",
        "fake",
        "--option",
        "mode=capture",
        "--prompt",
        "start",
    ]);
    assert!(
        rel.status.success(),
        "{}",
        String::from_utf8_lossy(&rel.stderr)
    );
    let id = String::from_utf8_lossy(&rel.stdout).trim().to_owned();
    let shown = relative(&["show", "me"]);
    assert!(shown.status.success());
    let shown: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    let cwd = Path::new(shown["working_directory"].as_str().unwrap());
    let env = wait_for(&cwd.join("env.txt"), Duration::from_secs(5));
    let get = |key: &str| {
        env.lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .map(str::to_owned)
    };
    let socket = get("TX_TMUX_SOCKET").unwrap();
    for (key, name) in [
        ("TX_CONFIG_DIR", "config"),
        ("TX_DATA_DIR", "data"),
        ("TX_STATE_DIR", "state"),
        ("TX_CACHE_DIR", "cache"),
        ("TX_RUN_DIR", "run"),
    ] {
        let value = get(key).unwrap_or_else(|| panic!("{key} not exported"));
        assert!(Path::new(&value).is_absolute(), "{key}={value}");
        // config and cache are not created by opening the core; compare through the parent.
        let value = Path::new(&value);
        assert_eq!(value.file_name().unwrap(), name, "{key}");
        assert_eq!(
            value.parent().unwrap().canonicalize().unwrap(),
            cli.dir.path().canonicalize().unwrap(),
            "{key}"
        );
    }
    assert_eq!(get("TX_APPNAME").as_deref(), Some("tx-ide"));
    assert!(Path::new(&socket).is_absolute());
    assert_eq!(
        Path::new(&socket).canonicalize().unwrap(),
        cli.dir.path().join("run/tmux.sock").canonicalize().unwrap()
    );
    // From inside the session: no flags, only the exported environment.
    let mut inner = Command::new(env!("CARGO_BIN_EXE_tx"));
    inner
        .args(["send", "me", "hello self"])
        .env("TX_TMUX_SOCKET", &socket)
        .env("TMUX", format!("{socket},0,0"))
        .env("TX_SESSION_ID", &id)
        .env_remove("HOME")
        .current_dir("/");
    for key in [
        "TX_CONFIG_DIR",
        "TX_DATA_DIR",
        "TX_STATE_DIR",
        "TX_CACHE_DIR",
        "TX_RUN_DIR",
    ] {
        inner.env(key, get(key).unwrap());
    }
    let inner = inner.output().unwrap();
    let typed = wait_for(&cwd.join("input.txt"), Duration::from_secs(5));
    let _ = Command::new("tmux")
        .arg("-S")
        .arg(&socket)
        .arg("kill-server")
        .output();
    assert!(
        inner.status.success(),
        "{}",
        String::from_utf8_lossy(&inner.stderr)
    );
    assert_eq!(
        typed,
        "<from-agent session=\"me\">hello self</from-agent>\n"
    );
}

/// A session that vanished without a hook reads `ended` in `ls` and `show`: both refresh first.
#[test]
fn ls_and_show_see_vanished_sessions_as_ended() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let shown = cli.create("shown");
    let listed = cli.create("listed");
    assert!(cli.tmux(&["kill-session", "-t", "=shown"]).status.success());
    let record: serde_json::Value = serde_json::from_str(&cli.ok(&["show", "shown"])).unwrap();
    assert_eq!(record["id"], shown.as_str());
    assert_eq!(record["state"], "ended");
    assert!(
        cli.tmux(&["kill-session", "-t", "=listed"])
            .status
            .success()
    );
    assert_eq!(cli.ok(&["ls"]), "");
    assert!(
        cli.ok(&["ls", "--ended"])
            .contains(&format!("{listed}\tlisted\tended\t"))
    );
}

/// `create` without `--engine` and `--role` takes `agent:` from the config file: built-in
/// defaults with no file, the file's values once written, and a flag beats the file.
#[test]
fn create_fills_unflagged_options_from_the_config_file() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let create = |name: &str, extra: &[&str]| {
        let cwd = cli.repository(name);
        let mut args = vec!["create", name, "--cwd", cwd.to_str().unwrap()];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["--prompt", "start"]);
        let output = cli.run(&args, &[], "");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let shown: serde_json::Value = serde_json::from_str(&cli.ok(&["show", name])).unwrap();
        shown
    };

    cli.write_yaml("agent:\n  engine: fake\n");
    let bare = create("bare", &[]);
    assert_eq!(bare["engine"], "fake");
    // No roles named: the default definition's `roles` apply at every launch.
    assert_eq!(bare["roles"], serde_json::json!([]));
    assert_eq!(bare["definition"]["agent"], "developer");
    assert_eq!(bare["ext"]["fake"]["effort"], "3");

    cli.write_yaml("agent:\n  engine: fake\n  roles: [COMMON]\n  model: sonnet\n  effort: low\n");
    let filed = create("filed", &[]);
    assert_eq!(filed["roles"], serde_json::json!(["COMMON"]));
    assert_eq!(filed["ext"]["fake"]["model"], "sonnet");
    assert_eq!(filed["ext"]["fake"]["effort"], "low");

    let flagged = create("flagged", &["--role", "REVIEWER", "--model", "opus"]);
    assert_eq!(flagged["roles"], serde_json::json!(["REVIEWER"]));
    assert_eq!(flagged["ext"]["fake"]["model"], "opus");
    assert_eq!(flagged["ext"]["fake"]["effort"], "low");

    // Effort from the file, `--effort`, and `--option` passes through in precedence order.
    cli.write_yaml("agent:\n  engine: fake\n  effort: 4\n");
    let leveled = create("leveled", &[]);
    assert_eq!(leveled["ext"]["fake"]["effort"], "4");
    let level_flag = create("level-flag", &["--effort", "1"]);
    assert_eq!(level_flag["ext"]["fake"]["effort"], "1");
    let level_option = create("level-option", &["--option", "effort=5"]);
    assert_eq!(level_option["ext"]["fake"]["effort"], "5");
}

/// An older install wrote `agent.roles: [COMMON, DEVELOPER]`, and `DEVELOPER` is no role any
/// more: every `tx create` without `--role` fails on it. The error says the role is from the
/// config file, and `tx config --minimize` names the value as what breaks `tx create`, not as a
/// matter of taste. A role named on the command line is the caller's own: no such word.
#[test]
fn roles_an_older_install_wrote_break_create_and_both_the_error_and_minimize_say_so() {
    let cli = Cli::with_fake_engine();
    let file = cli.state().join("config.yaml");
    cli.write_yaml("agent:\n  roles: [COMMON, DEVELOPER]\n  effort: high\n");
    let create = |extra: &[&str]| {
        let cwd = cli.repository("stale");
        let mut args = vec![
            "create",
            "stale",
            "--cwd",
            cwd.to_str().unwrap(),
            "--engine",
            "fake",
        ];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["--prompt", "start"]);
        let output = cli.run(&args, &[], "");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    let from_file = format!(": the role is from agent.roles in {}\n", file.display());
    let stderr = create(&[]);
    assert!(
        stderr.starts_with("tx: unknown role \"DEVELOPER\"") && stderr.ends_with(&from_file),
        "{stderr}"
    );
    let stderr = create(&["--role", "NOPE"]);
    assert!(
        stderr.starts_with("tx: unknown role \"NOPE\"") && !stderr.contains("agent.roles"),
        "{stderr}"
    );
    let out = cli.ok(&["config", "--minimize"]);
    // After the line that says nothing was dropped.
    let lines: Vec<&str> = out.lines().skip(1).collect();
    assert_eq!(
        lines,
        [
            "agent.roles: [COMMON, DEVELOPER] — breaks tx create: there is no role DEVELOPER; an \
             older install wrote this; today's default is []; delete the line",
            "agent.effort: high — an older install wrote this; today's default is 3; delete the \
             line to follow tx",
        ],
        "{out}"
    );
}

/// `help` names the config file it would read; a typo in it stops every other verb.
#[test]
fn help_names_the_config_file_and_a_bad_key_is_a_usage_error() {
    let cli = Cli::new();
    let help = cli.ok(&["help"]);
    assert!(
        help.contains(&format!(
            "Config file here: {}",
            cli.state().join("config.yaml").display()
        )),
        "{help}"
    );
    cli.write_yaml("agent:\n  modle: sonnet\n");
    let stderr = cli.fails(&["engines"], 2);
    assert!(stderr.contains("config.yaml"), "{stderr}");
    assert!(stderr.contains("modle"), "{stderr}");
    assert!(!stderr.contains("usage:"), "{stderr}");
}

/// With no plugin installed `tx` is its built-ins and nothing else: no plugin verb, no engine.
#[test]
fn without_a_plugin_tx_has_its_built_ins_and_no_engine() {
    let mut cli = Cli::new();
    let empty = cli.dir.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    cli.plugin_dirs = vec![empty];
    assert_eq!(cli.ok(&["plugins"]), "");
    assert_eq!(cli.ok(&["engines"]), "");
    assert!(cli.ok(&["process"]).contains("open NAME"));
    assert!(cli.fails(&["ui", "view"], 2).contains("unknown verb"));
    assert_eq!(cli.ok(&["ls"]), "");
    assert!(!cli.ok(&["help"]).contains("plugin verbs:"));
    let stderr = cli.fails(&["home"], 2);
    assert!(
        stderr.starts_with("tx: unknown verb \"home\"\n"),
        "{stderr}"
    );
    let repository = cli.repository("w");
    assert_eq!(
        cli.fails(
            &[
                "create",
                "x",
                "--cwd",
                repository.to_str().unwrap(),
                "--prompt",
                "hi"
            ],
            1
        ),
        "tx: engine claude is not enabled (enabled: )\n"
    );
}

/// tmux 3.7 and later refuse `send-keys` while the client they pick is read-only. They pick one
/// by the session of the sender, and one of any session when the sender's has none; the
/// recipient's session has no say.
#[test]
fn messages_are_submitted_while_a_read_only_client_is_attached() {
    if !common_cli::tmux_available() || !common_cli::python3_available() {
        eprintln!("tmux or python3 not available; skipping");
        return;
    }
    let cli = Cli::with_fake_engine();
    for name in ["watched", "first", "second"] {
        let repository = cli.repository(name);
        cli.ok(&[
            "create",
            name,
            "--cwd",
            repository.to_str().unwrap(),
            "--engine",
            "fake",
            "--option",
            "mode=capture",
            "--prompt",
            "start",
        ]);
        let typed = cwd_of(&cli, name).join("input.txt");
        assert!(cli.wait_for(5, || typed.exists()), "{name} never started");
    }
    // Attached until its input ends.
    let attach = |flags: &str, session: &str| {
        let client = Command::new("tmux")
            .arg("-S")
            .arg(cli.sock())
            .args(["-C", "attach-session", "-f", flags, "-t", session])
            .env_remove("TMUX")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let attached = || cli.tmux_out(&["list-clients", "-t", session]);
        assert!(cli.wait_for(5, || !attached().is_empty()));
        client
    };
    let send = |from: &str, to: &str| {
        let pane = cli.tmux_out(&["list-panes", "-t", &format!("={from}:"), "-F", "#{pane_id}"]);
        let tmux = format!("{},0,0", cli.sock().display());
        let text = format!("{from} to {to}");
        let output = cli.run(
            &["send", to, &text],
            &[("TMUX", &tmux), ("TMUX_PANE", &pane)],
            "",
        );
        let typed = cwd_of(&cli, to).join("input.txt");
        let submitted = cli.wait_for(2, || {
            std::fs::read_to_string(&typed)
                .unwrap()
                .lines()
                .any(|line| line.contains(&text))
        });
        (!submitted || !output.status.success())
            .then(|| format!("{text}: {}", String::from_utf8_lossy(&output.stderr)))
    };

    let mut watcher = attach("read-only", "=watched");
    let mut failures = vec![("no writable client", send("first", "second"))];
    let mut operator = attach("no-output", "=second");
    failures.push(("from the watched session", send("watched", "first")));
    failures.push(("to the watched session", send("first", "watched")));
    for client in [&mut watcher, &mut operator] {
        client.kill().unwrap();
        client.wait().unwrap();
    }
    failures.retain(|(_, failure)| failure.is_some());
    assert!(failures.is_empty(), "{failures:#?}");
}
