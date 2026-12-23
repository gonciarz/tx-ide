//! End-to-end tests for the `dev` plugin: `tx dev create <name>` bootstraps the standard XDG
//! directories for `TX_APPNAME=<name>`, and both humans and agents then use plain
//! `TX_APPNAME=<name> tx ...` with zero wrapper, zero live leakage, zero copied remotes,
//! `assistant` disabled by default, worktree binary overlays, and isolated engine homes.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tx_tests::Cli;

fn xdg_env(cli: &Cli) -> Vec<(&'static str, PathBuf)> {
    let base = cli.dir.path().join("xdg");
    let run = cli.dir.path().join("run");
    std::fs::create_dir_all(&run).unwrap();
    vec![
        ("XDG_CONFIG_HOME", base.join("config")),
        ("XDG_DATA_HOME", base.join("data")),
        ("XDG_STATE_HOME", base.join("state")),
        ("XDG_CACHE_HOME", base.join("cache")),
        ("XDG_RUNTIME_DIR", run),
    ]
}

fn wait_for_file(path: &Path) -> String {
    for _ in 0..50 {
        if let Ok(text) = std::fs::read_to_string(path)
            && !text.is_empty()
        {
            return text;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("{} never appeared", path.display());
}

fn run_dev_in(cli: &Cli, cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> String {
    let xdg = xdg_env(cli);
    let mut full_args = vec!["dev"];
    full_args.extend_from_slice(args);
    let mut env: Vec<(&str, &str)> = xdg
        .iter()
        .map(|(key, value)| (*key, value.to_str().unwrap()))
        .collect();
    env.extend_from_slice(extra_env);
    let output = cli
        .command(&full_args, &env)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "tx {full_args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn run_dev(cli: &Cli, args: &[&str], extra_env: &[(&str, &str)]) -> String {
    run_dev_in(cli, cli.dir.path(), args, extra_env)
}

/// Runs plain `TX_APPNAME=<name> tx <args...>` directly from an environment that still carries
/// inherited live `tx-ide` variables.
fn run_as_appname(cli: &Cli, name: &str, args: &[&str], extra_env: &[(&str, &str)]) -> String {
    let xdg = xdg_env(cli);
    let mut command = Command::new(tx_tests::tx_bin());
    command
        .args(args)
        .env("TX_ORIGIN_APPNAME", "tx-ide")
        .env("TX_APPNAME", name)
        .env("TX_CONFIG_DIR", cli.state())
        .env("TX_DATA_DIR", cli.state())
        .env("TX_STATE_DIR", cli.state())
        .env("TX_CACHE_DIR", cli.state())
        .env("TX_RUN_DIR", cli.state())
        .env("TX_TMUX_SOCKET", cli.sock())
        .env("TX_SESSION_ID", "00000000-0000-4000-8000-000000000099")
        .env("TMUX", "/tmp/fake-live.sock,123,0")
        .env_remove("TX_PLUGIN_PATH")
        .env_remove("TX_PROFILE_PATH")
        .env_remove("TX_SKILL_PATH")
        .env_remove("TX_CONFIG_FILE")
        .env_remove("TX_SESSION_ENV");
    for (key, value) in &xdg {
        command.env(key, value);
    }
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "TX_APPNAME={name} tx {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Runs plain `TX_APPNAME=<name> txi <args...>` directly from an environment that still carries
/// inherited live `tx-ide` variables.
fn run_txi_as_appname(cli: &Cli, name: &str, args: &[&str], extra_env: &[(&str, &str)]) -> String {
    let xdg = xdg_env(cli);
    let mut command = Command::new(tx_tests::txi_bin());
    command
        .args(args)
        .env("TX_ORIGIN_APPNAME", "tx-ide")
        .env("TX_APPNAME", name)
        .env("TX_CONFIG_DIR", cli.state())
        .env("TX_DATA_DIR", cli.state())
        .env("TX_STATE_DIR", cli.state())
        .env("TX_CACHE_DIR", cli.state())
        .env("TX_RUN_DIR", cli.state())
        .env("TX_TMUX_SOCKET", cli.sock())
        .env("TX_SESSION_ID", "00000000-0000-4000-8000-000000000099")
        .env("TMUX", "/tmp/fake-live.sock,123,0")
        .env_remove("TX_PLUGIN_PATH")
        .env_remove("TX_PROFILE_PATH")
        .env_remove("TX_SKILL_PATH")
        .env_remove("TX_CONFIG_FILE")
        .env_remove("TX_SESSION_ENV");
    for (key, value) in &xdg {
        command.env(key, value);
    }
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "TX_APPNAME={name} txi {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn wait_for_pane_text(socket: &Path, target: &str, expected: &str) -> String {
    let mut last = String::new();
    for _ in 0..50 {
        let output = Command::new("tmux")
            .env_remove("TMUX")
            .args(["-N", "-S"])
            .arg(socket)
            .args(["capture-pane", "-p", "-J", "-t", target])
            .output()
            .unwrap();
        if output.status.success() {
            last = String::from_utf8_lossy(&output.stdout).into_owned();
            if last.contains(expected) {
                return last;
            }
        } else {
            last = format!(
                "capture-pane failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("pane {target} never contained {expected:?}:\n{last}");
}

#[test]
fn plain_tx_appname_works_directly_from_live_agent_env_with_full_isolation() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["dev"]);

    let live_env = [
        ("TX_ORIGIN_APPNAME", "tx-ide"),
        ("TX_APPNAME", "tx-ide"),
        ("TX_SESSION_ID", "00000000-0000-4000-8000-000000000099"),
        ("TMUX", "/tmp/fake-live.sock,123,0"),
    ];

    let data_dir = PathBuf::from(
        run_dev(&cli, &["create", "alpha", "--fake-engine"], &live_env)
            .trim()
            .to_owned(),
    );
    let xdg = cli.dir.path().join("xdg");
    assert_eq!(data_dir, xdg.join("data/alpha"));
    assert!(xdg.join("state/alpha/dev-instance.json").is_file());
    assert!(xdg.join("data/alpha/update-version").is_file());
    assert!(xdg.join("config/alpha/tmux.conf").is_file());
    assert!(xdg.join("data/alpha/repos/scratch/.git").is_dir());

    let scratch = data_dir.join("repos/scratch");
    run_as_appname(
        &cli,
        "alpha",
        &[
            "create",
            "probe",
            "--cwd",
            scratch.to_str().unwrap(),
            "--option",
            "mode=capture",
            "--prompt",
            "hello",
        ],
        &[],
    );

    let live_agents: serde_json::Value = serde_json::from_str(&cli.ok(&["ls", "--json"])).unwrap();
    assert!(live_agents.as_array().unwrap().is_empty(), "{live_agents}");

    let shown: serde_json::Value =
        serde_json::from_str(&run_as_appname(&cli, "alpha", &["show", "probe"], &[])).unwrap();
    let worktree = PathBuf::from(shown["working_directory"].as_str().unwrap());
    let env_text = wait_for_file(&worktree.join("env.txt"));
    let env_map: std::collections::HashMap<&str, &str> = env_text
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    assert_eq!(env_map.get("TX_APPNAME"), Some(&"alpha"));
    assert_eq!(env_map.get("TX_ORIGIN_APPNAME"), Some(&"alpha"));
    assert_eq!(PathBuf::from(env_map["TX_DATA_DIR"]), data_dir);
    assert_ne!(
        env_map.get("TX_SESSION_ID"),
        Some(&"00000000-0000-4000-8000-000000000099")
    );

    let listed: serde_json::Value =
        serde_json::from_str(&run_dev(&cli, &["ls", "--json"], &live_env)).unwrap();
    let rows = listed.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "alpha");
    assert_eq!(rows[0]["running"], true);
    assert_eq!(rows[0]["agents"], 1);

    run_dev(&cli, &["stop", "alpha"], &live_env);
    assert!(xdg.join("state/alpha/dev-instance.json").is_file());
    let after_stop: serde_json::Value =
        serde_json::from_str(&run_dev(&cli, &["ls", "--json"], &live_env)).unwrap();
    assert_eq!(after_stop[0]["running"], false);

    run_dev(&cli, &["rm", "alpha"], &live_env);
    assert!(!xdg.join("config/alpha").exists());
    assert!(!xdg.join("data/alpha").exists());
    assert!(!xdg.join("state/alpha").exists());
    assert!(!xdg.join("cache/alpha").exists());
    assert!(!cli.dir.path().join("run/alpha").exists());
}

#[test]
fn two_dev_instances_do_not_pollute_each_other() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["dev"]);

    let one_data = PathBuf::from(
        run_dev(&cli, &["create", "one", "--fake-engine"], &[])
            .trim()
            .to_owned(),
    );
    let two_data = PathBuf::from(
        run_dev(&cli, &["create", "two", "--fake-engine"], &[])
            .trim()
            .to_owned(),
    );

    run_as_appname(
        &cli,
        "one",
        &[
            "create",
            "worker",
            "--cwd",
            one_data.join("repos/scratch").to_str().unwrap(),
            "--prompt",
            "one",
        ],
        &[],
    );
    run_as_appname(
        &cli,
        "two",
        &[
            "create",
            "worker",
            "--cwd",
            two_data.join("repos/scratch").to_str().unwrap(),
            "--prompt",
            "two",
        ],
        &[],
    );

    let one_record: serde_json::Value =
        serde_json::from_str(&run_as_appname(&cli, "one", &["show", "worker"], &[])).unwrap();
    let two_record: serde_json::Value =
        serde_json::from_str(&run_as_appname(&cli, "two", &["show", "worker"], &[])).unwrap();
    assert_ne!(one_record["id"], two_record["id"]);

    run_dev(&cli, &["stop", "one"], &[]);
    let two_ls: serde_json::Value =
        serde_json::from_str(&run_as_appname(&cli, "two", &["ls", "--json"], &[])).unwrap();
    assert_eq!(two_ls.as_array().unwrap().len(), 1);

    run_dev(&cli, &["rm", "one"], &[]);
    run_dev(&cli, &["rm", "two"], &[]);
}

#[test]
fn remotes_are_never_copied_and_assistant_is_disabled_by_default() {
    let cli = Cli::with_plugins(&["dev"]);
    tx_tests::write_plugin(
        &cli.plugin_dirs[0],
        "assistant",
        "api: 1\nid: assistant\ndescription: Stub assistant.\n",
        &[],
    );
    cli.write_yaml(
        "theme: tokyo-night\nremotes:\n  vps-wiktor: wiktor@vps.invalid\n  studio:\n    ssh: studio.invalid\n    tag: mac\n",
    );

    run_dev(&cli, &["create", "safe"], &[]);
    let xdg = cli.dir.path().join("xdg");
    let safe_config =
        tx_core::host::user_config::load(&xdg.join("config/safe/config.yaml")).unwrap();
    assert!(safe_config.remotes.is_empty(), "{:?}", safe_config.remotes);
    assert!(!tx_core::host::user_config::entries(&safe_config.plugins)["assistant"].enabled);

    run_dev(&cli, &["rm", "safe"], &[]);
}

#[test]
fn engine_homes_are_isolated_via_config_yaml_under_plain_tx_appname() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["dev"]);

    tx_tests::write_plugin(
        &cli.plugin_dirs[0],
        "engine-synth",
        "api: 1\nid: engine-synth\ndescription: Synthetic engine.\n\
         engine:\n  kind: synth\n  bin: synth-bin\n  config_dir_env: SYNTH_ENGINE_HOME\n",
        &[("synth-bin", "exit 0")],
    );

    let iso_data = PathBuf::from(
        run_dev(&cli, &["create", "iso", "--fake-engine"], &[])
            .trim()
            .to_owned(),
    );
    let expected_home = cli.dir.path().join("xdg/state/iso/engines/synth");

    run_as_appname(
        &cli,
        "iso",
        &[
            "create",
            "check",
            "--cwd",
            iso_data.join("repos/scratch").to_str().unwrap(),
            "--option",
            "mode=capture",
            "--prompt",
            "go",
        ],
        &[],
    );
    let shown: serde_json::Value =
        serde_json::from_str(&run_as_appname(&cli, "iso", &["show", "check"], &[])).unwrap();
    let worktree = PathBuf::from(shown["working_directory"].as_str().unwrap());
    let env_text = wait_for_file(&worktree.join("env.txt"));
    assert!(
        env_text.contains(&format!("SYNTH_ENGINE_HOME={}", expected_home.display())),
        "{env_text}"
    );

    run_dev(&cli, &["create", "hostmode"], &[]);
    let host_config =
        tx_core::host::user_config::load(&cli.dir.path().join("xdg/config/hostmode/config.yaml"))
            .unwrap();
    assert!(!host_config.env.contains_key("SYNTH_ENGINE_HOME"));

    run_dev(&cli, &["rm", "iso"], &[]);
    run_dev(&cli, &["rm", "hostmode"], &[]);
}

#[test]
fn worktree_overlay_picks_up_built_binaries() {
    let cli = Cli::with_plugins(&["dev"]);

    let fake_repo = cli.dir.path().join("fake-repo");
    std::fs::create_dir_all(fake_repo.join("tx-core")).unwrap();
    std::fs::write(
        fake_repo.join("tx-core/Cargo.toml"),
        "[package]\nname = \"tx-core\"\n",
    )
    .unwrap();
    let plugin_dir = fake_repo.join("plugins/hello");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("plugin.yaml"),
        "api: 1\nid: hello\ndescription: Overlay test plugin.\n\
         verbs:\n  - name: hello\n    usage: \"hello\"\n    bin: tx-hello\n",
    )
    .unwrap();
    let target_debug = fake_repo.join("target/debug");
    std::fs::create_dir_all(&target_debug).unwrap();
    let binary = target_debug.join("tx-hello");
    std::fs::write(&binary, "#!/bin/sh\necho overlaid-v1\n").unwrap();
    std::fs::set_permissions(
        &binary,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();

    run_dev_in(&cli, &fake_repo, &["create", "dev1"], &[]);
    assert_eq!(run_as_appname(&cli, "dev1", &["hello"], &[]).trim(), "overlaid-v1");

    let listed: serde_json::Value =
        serde_json::from_str(&run_dev(&cli, &["ls", "--json"], &[])).unwrap();
    assert_eq!(listed[0]["overlaid_bins"], serde_json::json!(["tx-hello"]));

    std::fs::write(&binary, "#!/bin/sh\necho overlaid-v2\n").unwrap();
    assert_eq!(run_as_appname(&cli, "dev1", &["hello"], &[]).trim(), "overlaid-v2");

    run_dev(&cli, &["rm", "dev1"], &[]);
}

#[test]
fn ui_dev_instance_generates_tmux_conf_and_starts_discoverable_home_view() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["dev", "ui"]);
    let data_dir = PathBuf::from(run_dev(&cli, &["create", "uitest"], &[]).trim().to_owned());
    let tmux_conf = std::fs::read_to_string(data_dir.join("tmux.conf")).unwrap();
    assert!(
        tmux_conf.contains(&format!("set -g @tx-data \"{}\"", data_dir.display())),
        "{tmux_conf}"
    );
    assert!(
        !tmux_conf.contains(&cli.state().to_string_lossy().into_owned()),
        "dev instance tmux.conf must never reference the live state dir:\n{tmux_conf}"
    );
    assert!(
        tmux_conf.contains(&format!(
            "source-file -q \"{}\"",
            cli.dir.path().join("xdg/config/uitest/tmux.conf").display()
        )),
        "{tmux_conf}"
    );

    // The server starts automatically with an attachable `home` view and `dev:uitest` mark so
    // `prefix+s` can discover and enter it immediately.
    let listed: serde_json::Value =
        serde_json::from_str(&run_dev(&cli, &["ls", "--json"], &[])).unwrap();
    let row = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "uitest")
        .expect("uitest in dev ls");
    assert_eq!(row["running"], true, "{row}");

    let socket = PathBuf::from(row["socket"].as_str().unwrap());
    let probe = Command::new("tmux")
        .env_remove("TMUX")
        .args(["-N", "-S"])
        .arg(&socket)
        .args([
            "list-sessions",
            "-F",
            "#{@tx-mark}\t#{@tx-view}\t#{@tx-view-kind}\t#{session_name}",
        ])
        .output()
        .unwrap();
    assert!(probe.status.success(), "{probe:?}");
    let sessions = String::from_utf8_lossy(&probe.stdout);
    assert!(
        sessions.lines().any(|line| line == "dev:uitest\t1\thome\thome"),
        "expected attachable home view with dev:uitest mark:\n{sessions}"
    );

    run_dev(&cli, &["rm", "uitest"], &[]);
}

#[test]
fn worktree_overlay_skips_tx_binary_without_origin_guard() {
    let cli = Cli::with_plugins(&["dev"]);
    let fake_repo = cli.dir.path().join("old-repo");
    std::fs::create_dir_all(fake_repo.join("tx-core")).unwrap();
    std::fs::create_dir_all(fake_repo.join("plugins")).unwrap();
    std::fs::write(
        fake_repo.join("tx-core/Cargo.toml"),
        "[package]\nname = \"tx-core\"\n",
    )
    .unwrap();
    let target_debug = fake_repo.join("target/debug");
    std::fs::create_dir_all(&target_debug).unwrap();
    // Stand-in for an older `tx` binary that ignores TX_ORIGIN_APPNAME and obeys TX_CONFIG_DIR.
    let old_tx = target_debug.join("tx");
    std::fs::write(&old_tx, "#!/bin/sh\necho \"$TX_CONFIG_DIR/config.yaml\"\n").unwrap();
    std::fs::set_permissions(
        &old_tx,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();

    run_dev_in(&cli, &fake_repo, &["create", "guarded"], &[]);
    let listed: serde_json::Value =
        serde_json::from_str(&run_dev(&cli, &["ls", "--json"], &[])).unwrap();
    let row = &listed[0];
    assert_eq!(row["overlaid_bins"], serde_json::json!([]));
    assert_ne!(
        PathBuf::from(row["tx_bin"].as_str().unwrap()),
        old_tx,
        "must not overlay a tx binary that lacks TX_ORIGIN_APPNAME support"
    );

    run_dev(&cli, &["rm", "guarded"], &[]);
}

#[test]
fn refuses_to_touch_live_tx_ide() {
    let cli = Cli::with_plugins(&["dev"]);
    let xdg = xdg_env(&cli);
    let env: Vec<(&str, &str)> = xdg
        .iter()
        .map(|(key, value)| (*key, value.to_str().unwrap()))
        .collect();
    for verb in ["create", "attach", "stop", "rm"] {
        let output = cli.run(&["dev", verb, "tx-ide"], &env, "");
        assert_eq!(output.status.code(), Some(2), "{verb}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("cannot use \"tx-ide\""),
            "{verb}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn dev_attach_rejects_missing_or_unknown_instance() {
    let cli = Cli::with_plugins(&["dev", "ui"]);
    let xdg = xdg_env(&cli);
    let env: Vec<(&str, &str)> = xdg
        .iter()
        .map(|(key, value)| (*key, value.to_str().unwrap()))
        .collect();

    let missing_arg = cli.run(&["dev", "attach"], &env, "");
    assert_eq!(missing_arg.status.code(), Some(2));

    let unknown = cli.run(&["dev", "attach", "ghost"], &env, "");
    assert_eq!(unknown.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("does not exist"),
        "{}",
        String::from_utf8_lossy(&unknown.stderr)
    );
}

#[test]
fn fake_engine_sessions_are_persistent_and_support_hook_states() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["dev"]);

    let data_dir = PathBuf::from(
        run_dev(&cli, &["create", "persist", "--fake-engine"], &[])
            .trim()
            .to_owned(),
    );
    let scratch = data_dir.join("repos/scratch");
    let agent_id = run_as_appname(
        &cli,
        "persist",
        &[
            "create",
            "worker",
            "--cwd",
            scratch.to_str().unwrap(),
            "--prompt",
            "stay alive for review",
        ],
        &[],
    )
    .trim()
    .to_owned();

    let listed: serde_json::Value =
        serde_json::from_str(&run_dev(&cli, &["ls", "--json"], &[])).unwrap();
    let socket = PathBuf::from(listed[0]["socket"].as_str().unwrap());

    let captured = wait_for_pane_text(&socket, "=worker:", "persistent fake-engine session");
    assert!(captured.contains("tx dev fake agent: worker"), "{captured}");
    assert!(
        captured.contains("prompt: stay alive for review"),
        "{captured}"
    );

    let start_command = Command::new("tmux")
        .env_remove("TMUX")
        .args(["-N", "-S"])
        .arg(&socket)
        .args(["list-panes", "-t", "=worker:", "-F", "#{pane_start_command}"])
        .output()
        .unwrap();
    assert!(start_command.status.success(), "{start_command:?}");
    let command_text = String::from_utf8_lossy(&start_command.stdout);
    assert!(
        !command_text.contains("sleep 600"),
        "dev fake engine must not expire after sleep 600:\n{command_text}"
    );
    assert!(
        command_text.contains("--fake-engine-session"),
        "expected persistent Rust fake-engine session:\n{command_text}"
    );

    for (hook, expected_state) in [
        ("Stop", "idle"),
        ("PermissionRequest", "waiting"),
        ("UserPromptSubmit", "working"),
    ] {
        run_txi_as_appname(
            &cli,
            "persist",
            &["hook", hook],
            &[("TX_SESSION_ID", &agent_id)],
        );
        let shown: serde_json::Value =
            serde_json::from_str(&run_as_appname(&cli, "persist", &["show", "worker"], &[]))
                .unwrap();
        assert_eq!(shown["state"], expected_state, "after {hook}: {shown}");
    }

    run_as_appname(&cli, "persist", &["stop", "worker"], &[]);
    let after_stop: serde_json::Value =
        serde_json::from_str(&run_as_appname(&cli, "persist", &["ls", "--json"], &[])).unwrap();
    assert!(after_stop.as_array().unwrap().is_empty(), "{after_stop}");

    run_dev(&cli, &["rm", "persist"], &[]);
}

#[test]
fn feature_testing_layout_view_replaces_bare_home_and_is_discoverable() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["dev", "ui", "layouts"]);

    let data_dir = PathBuf::from(
        run_dev(&cli, &["create", "layouttest", "--fake-engine"], &[])
            .trim()
            .to_owned(),
    );
    let scratch = data_dir.join("repos/scratch");
    run_as_appname(
        &cli,
        "layouttest",
        &[
            "create",
            "worker",
            "--cwd",
            scratch.to_str().unwrap(),
            "--prompt",
            "feature pane agent",
        ],
        &[],
    );

    let checklist_path = data_dir.join("manual-tests.md");
    std::fs::write(
        &checklist_path,
        "# Manual Test Cases\n\n\
         1. Inspect feature pane\n\
            - Steps: Focus the left pane and inspect output.\n\
            - Keys: prefix+o\n\
            - Expected: Persistent fake agent banner is visible.\n",
    )
    .unwrap();

    let layout_path = PathBuf::from(
        run_as_appname(&cli, "layouttest", &["layout", "path", "feature-test"], &[])
            .trim()
            .to_owned(),
    );
    std::fs::create_dir_all(layout_path.parent().unwrap()).unwrap();
    std::fs::write(
        &layout_path,
        format!(
            "panes:\n  - attach: worker\n  - command: tail -n +1 -f {}\n    split: right\n    of: 0\n    size: 45%\n",
            checklist_path.display()
        ),
    )
    .unwrap();

    let checked = run_as_appname(
        &cli,
        "layouttest",
        &["layout", "check", "feature-test"],
        &[],
    );
    assert_eq!(checked.trim(), "feature-test ok: 2 panes");

    run_as_appname(
        &cli,
        "layouttest",
        &[
            "layout",
            "open",
            "feature-test",
            "--cwd",
            scratch.to_str().unwrap(),
            "--tag",
            "feature-test",
            "--detach",
        ],
        &[],
    );
    run_as_appname(&cli, "layouttest", &["ui", "view", "close", "home"], &[]);

    let views = run_as_appname(&cli, "layouttest", &["ui", "view", "ls"], &[]);
    assert_eq!(views.trim(), "feature-test-scratch");

    let listed: serde_json::Value =
        serde_json::from_str(&run_dev(&cli, &["ls", "--json"], &[])).unwrap();
    let socket = PathBuf::from(listed[0]["socket"].as_str().unwrap());

    let sessions_output = Command::new("tmux")
        .env_remove("TMUX")
        .args(["-N", "-S"])
        .arg(&socket)
        .args([
            "list-sessions",
            "-F",
            "#{@tx-mark}\t#{@tx-view}\t#{@tx-view-kind}\t#{session_name}",
        ])
        .output()
        .unwrap();
    assert!(sessions_output.status.success(), "{sessions_output:?}");
    let sessions = String::from_utf8_lossy(&sessions_output.stdout);
    assert!(
        sessions
            .lines()
            .any(|line| line == "dev:layouttest\t1\tlayout\tfeature-test-scratch"),
        "expected discoverable feature layout view:\n{sessions}"
    );
    assert!(
        !sessions.lines().any(|line| line.ends_with("\thome\thome")),
        "bare home should be closed once testing layout is open:\n{sessions}"
    );

    let panes_output = Command::new("tmux")
        .env_remove("TMUX")
        .args(["-N", "-S"])
        .arg(&socket)
        .args([
            "list-panes",
            "-t",
            "=feature-test-scratch:",
            "-F",
            "#{pane_id}",
        ])
        .output()
        .unwrap();
    assert!(panes_output.status.success(), "{panes_output:?}");
    let pane_ids: Vec<&str> = std::str::from_utf8(&panes_output.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(pane_ids.len(), 2, "{pane_ids:?}");

    let checklist_pane = wait_for_pane_text(&socket, pane_ids[1], "1. Inspect feature pane");
    assert!(
        checklist_pane.contains("Keys: prefix+o"),
        "{checklist_pane}"
    );
    assert!(
        checklist_pane.contains("Expected: Persistent fake agent banner is visible."),
        "{checklist_pane}"
    );

    run_dev(&cli, &["rm", "layouttest"], &[]);
}
