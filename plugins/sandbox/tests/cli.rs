//! End-to-end tests for the `sandbox` plugin: full isolation from a live instance, parallel
//! sandboxes, worktree binary overlay, safe-by-default remotes, engine-home isolation, and clean
//! teardown.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tx_tests::Cli;

fn state_home(cli: &Cli) -> PathBuf {
    cli.dir.path().join("xdg-state")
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

fn run_sandbox(cli: &Cli, args: &[&str], extra_env: &[(&str, &str)]) -> String {
    let state = state_home(cli);
    let mut full_args = vec!["sandbox"];
    full_args.extend_from_slice(args);
    let mut env = vec![("XDG_STATE_HOME", state.to_str().unwrap())];
    env.extend_from_slice(extra_env);
    let output = cli.run(&full_args, &env, "");
    assert!(
        output.status.success(),
        "tx {full_args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn sandbox_is_isolated_from_live_and_starts_its_own_agent_and_server() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins(&["sandbox"]);

    // Simulate running from inside a live tx-ide agent session with all live env vars set.
    let live_env = [
        ("TX_ORIGIN_APPNAME", "tx-ide"),
        ("TX_APPNAME", "tx-ide"),
        ("TX_SESSION_ID", "00000000-0000-4000-8000-000000000099"),
        ("TMUX", "/tmp/fake-live.sock,123,0"),
    ];

    let created = run_sandbox(
        &cli,
        &["create", "alpha", "--installed", "--fake-engine"],
        &live_env,
    );
    let alpha_dir = PathBuf::from(created.trim());
    assert!(alpha_dir.join("sandbox.json").is_file());
    assert!(alpha_dir.join("data/update-version").is_file());
    assert!(alpha_dir.join("config/tmux.conf").is_file());
    assert!(alpha_dir.join("repos/scratch/.git").is_dir());

    let scratch = alpha_dir.join("repos/scratch");
    run_sandbox(
        &cli,
        &[
            "run",
            "alpha",
            "--",
            "create",
            "probe",
            "--cwd",
            scratch.to_str().unwrap(),
            "--option",
            "mode=capture",
            "--prompt",
            "hello",
        ],
        &live_env,
    );

    // Live core must have zero agents.
    let live_agents: serde_json::Value = serde_json::from_str(&cli.ok(&["ls", "--json"])).unwrap();
    assert!(live_agents.as_array().unwrap().is_empty(), "{live_agents}");

    // Sandbox sees its own agent.
    let shown: serde_json::Value =
        serde_json::from_str(&run_sandbox(&cli, &["alpha", "--", "show", "probe"], &live_env))
            .unwrap();
    let worktree = PathBuf::from(shown["working_directory"].as_str().unwrap());
    let env_text = wait_for_file(&worktree.join("env.txt"));
    let env_map: std::collections::HashMap<&str, &str> = env_text
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    assert_eq!(env_map.get("TX_APPNAME"), Some(&"tx-sandbox-alpha"));
    assert_eq!(env_map.get("TX_ORIGIN_APPNAME"), Some(&"tx-sandbox-alpha"));
    assert_eq!(
        PathBuf::from(env_map["TX_DATA_DIR"]),
        alpha_dir.join("data")
    );
    assert_ne!(
        env_map.get("TX_SESSION_ID"),
        Some(&"00000000-0000-4000-8000-000000000099")
    );

    // `ls --json` reports the sandbox running with 1 agent.
    let listed: serde_json::Value =
        serde_json::from_str(&run_sandbox(&cli, &["ls", "--json"], &live_env)).unwrap();
    let rows = listed.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "alpha");
    assert_eq!(rows[0]["running"], true);
    assert_eq!(rows[0]["agents"], 1);

    // `stop` stops the server but preserves files on disk.
    run_sandbox(&cli, &["stop", "alpha"], &live_env);
    assert!(alpha_dir.join("sandbox.json").is_file());
    let after_stop: serde_json::Value =
        serde_json::from_str(&run_sandbox(&cli, &["ls", "--json"], &live_env)).unwrap();
    assert_eq!(after_stop[0]["running"], false);

    // `rm` removes both the sandbox dir and its /tmp run dir.
    let socket = PathBuf::from(rows[0]["socket"].as_str().unwrap());
    run_sandbox(&cli, &["rm", "alpha"], &live_env);
    assert!(!alpha_dir.exists());
    assert!(!socket.parent().unwrap().exists());
}

#[test]
fn two_sandboxes_do_not_pollute_each_other() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins(&["sandbox"]);

    let one_dir = PathBuf::from(
        run_sandbox(&cli, &["create", "one", "--installed", "--fake-engine"], &[])
            .trim()
            .to_owned(),
    );
    let two_dir = PathBuf::from(
        run_sandbox(&cli, &["create", "two", "--installed", "--fake-engine"], &[])
            .trim()
            .to_owned(),
    );

    run_sandbox(
        &cli,
        &[
            "one",
            "--",
            "create",
            "worker",
            "--cwd",
            one_dir.join("repos/scratch").to_str().unwrap(),
            "--prompt",
            "one",
        ],
        &[],
    );
    run_sandbox(
        &cli,
        &[
            "two",
            "--",
            "create",
            "worker",
            "--cwd",
            two_dir.join("repos/scratch").to_str().unwrap(),
            "--prompt",
            "two",
        ],
        &[],
    );

    let one_id: serde_json::Value =
        serde_json::from_str(&run_sandbox(&cli, &["one", "--", "show", "worker"], &[])).unwrap();
    let two_id: serde_json::Value =
        serde_json::from_str(&run_sandbox(&cli, &["two", "--", "show", "worker"], &[])).unwrap();
    assert_ne!(one_id["id"], two_id["id"]);

    // Stopping `one` must leave `two`'s agent running.
    run_sandbox(&cli, &["stop", "one"], &[]);
    let two_ls: serde_json::Value =
        serde_json::from_str(&run_sandbox(&cli, &["two", "--", "ls", "--json"], &[])).unwrap();
    assert_eq!(two_ls.as_array().unwrap().len(), 1);

    run_sandbox(&cli, &["rm", "one"], &[]);
    run_sandbox(&cli, &["rm", "two"], &[]);
}

#[test]
fn remotes_are_never_copied_from_live_config() {
    let cli = Cli::with_plugins(&["sandbox"]);
    cli.write_yaml(
        "theme: tokyo-night\nremotes:\n  vps-wiktor: wiktor@vps.invalid\n  studio:\n    ssh: studio.invalid\n    tag: mac\n",
    );

    // Default: clean config with zero remotes.
    let safe_dir = PathBuf::from(
        run_sandbox(&cli, &["create", "safe", "--installed"], &[])
            .trim()
            .to_owned(),
    );
    let safe_config =
        tx_core::host::user_config::load(&safe_dir.join("config/config.yaml")).unwrap();
    assert!(safe_config.remotes.is_empty(), "{:?}", safe_config.remotes);

    // Even with `--copy-config`, non-remote settings copy over while `remotes:` is stripped.
    let copied_dir = PathBuf::from(
        run_sandbox(
            &cli,
            &["create", "copied", "--installed", "--copy-config"],
            &[],
        )
        .trim()
        .to_owned(),
    );
    let copied_config =
        tx_core::host::user_config::load(&copied_dir.join("config/config.yaml")).unwrap();
    assert_eq!(copied_config.theme.name, "tokyo-night");
    assert!(
        copied_config.remotes.is_empty(),
        "{:?}",
        copied_config.remotes
    );

    run_sandbox(&cli, &["rm", "safe"], &[]);
    run_sandbox(&cli, &["rm", "copied"], &[]);
}

#[test]
fn engine_homes_are_isolated_from_manifest_config_dir_env() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins(&["sandbox"]);

    // Add a synthetic engine plugin declaring `config_dir_env: SYNTH_ENGINE_HOME` in the live
    // plugin root so the sandbox discovers it generically.
    let shipped_root = &cli.plugin_dirs[0];
    tx_tests::write_plugin(
        shipped_root,
        "engine-synth",
        "api: 1\nid: engine-synth\ndescription: Synthetic engine.\n\
         engine:\n  kind: synth\n  bin: synth-bin\n  config_dir_env: SYNTH_ENGINE_HOME\n",
        &[("synth-bin", "exit 0")],
    );

    let iso_dir = PathBuf::from(
        run_sandbox(&cli, &["create", "iso", "--installed", "--fake-engine"], &[])
            .trim()
            .to_owned(),
    );
    let env_out = run_sandbox(&cli, &["env", "iso"], &[]);
    let expected_home = iso_dir.join("engines/synth");
    assert!(
        env_out.contains(&format!(
            "export SYNTH_ENGINE_HOME='{}'",
            expected_home.display()
        )),
        "{env_out}"
    );
    assert!(env_out.contains("export TX_SESSION_ENV="), "{env_out}");

    // Verify a spawned agent inside `iso` inherits SYNTH_ENGINE_HOME via TX_SESSION_ENV.
    run_sandbox(
        &cli,
        &[
            "iso",
            "--",
            "create",
            "check",
            "--cwd",
            iso_dir.join("repos/scratch").to_str().unwrap(),
            "--option",
            "mode=capture",
            "--prompt",
            "go",
        ],
        &[],
    );
    let shown: serde_json::Value =
        serde_json::from_str(&run_sandbox(&cli, &["iso", "--", "show", "check"], &[])).unwrap();
    let worktree = PathBuf::from(shown["working_directory"].as_str().unwrap());
    let env_text = wait_for_file(&worktree.join("env.txt"));
    assert!(
        env_text.contains(&format!("SYNTH_ENGINE_HOME={}", expected_home.display())),
        "{env_text}"
    );

    // With `--engine-homes host`, SYNTH_ENGINE_HOME is not overridden.
    let _host_dir = run_sandbox(
        &cli,
        &["create", "hostmode", "--installed", "--engine-homes", "host"],
        &[],
    );
    let host_env = run_sandbox(&cli, &["env", "hostmode"], &[]);
    assert!(!host_env.contains("SYNTH_ENGINE_HOME"), "{host_env}");

    run_sandbox(&cli, &["rm", "iso"], &[]);
    run_sandbox(&cli, &["rm", "hostmode"], &[]);
}

#[test]
fn worktree_overlay_uses_built_binaries_and_clone_strips_origin() {
    let cli = Cli::with_plugins(&["sandbox"]);

    // Build a synthetic mini tx-ide checkout with one compiled plugin binary in target/debug.
    let fake_repo = cli.dir.path().join("fake-repo");
    std::fs::create_dir_all(fake_repo.join("tx-core")).unwrap();
    std::fs::write(fake_repo.join("tx-core/Cargo.toml"), "[package]\nname = \"tx-core\"\n").unwrap();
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

    run_sandbox(
        &cli,
        &[
            "create",
            "dev",
            "--from-repo",
            fake_repo.to_str().unwrap(),
            "--profile",
            "debug",
        ],
        &[],
    );
    assert_eq!(run_sandbox(&cli, &["dev", "--", "hello"], &[]).trim(), "overlaid-v1");

    let listed: serde_json::Value =
        serde_json::from_str(&run_sandbox(&cli, &["ls", "--json"], &[])).unwrap();
    assert_eq!(listed[0]["overlaid_bins"], serde_json::json!(["tx-hello"]));

    // Updating the overlaid binary in target/debug takes effect immediately via symlink.
    std::fs::write(&binary, "#!/bin/sh\necho overlaid-v2\n").unwrap();
    assert_eq!(run_sandbox(&cli, &["dev", "--", "hello"], &[]).trim(), "overlaid-v2");

    // `clone` makes a local clone with `origin` removed so nothing can push to the host repo.
    let host_repo = cli.repository("host-repo");
    let cloned = PathBuf::from(
        run_sandbox(&cli, &["clone", "dev", host_repo.to_str().unwrap()], &[])
            .trim()
            .to_owned(),
    );
    assert!(cloned.join(".git").is_dir());
    let remotes = Command::new("git")
        .arg("-C")
        .arg(&cloned)
        .arg("remote")
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&remotes.stdout).trim().is_empty(),
        "origin should be stripped: {}",
        String::from_utf8_lossy(&remotes.stdout)
    );

    run_sandbox(&cli, &["rm", "dev"], &[]);
}

#[test]
fn shorthand_run_auto_creates_sandbox_on_first_use() {
    let cli = Cli::with_plugins(&["sandbox"]);
    let output = run_sandbox(&cli, &["quick", "--", "plugins", "--json"], &[]);
    let plugins: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert!(plugins.is_array(), "{output}");
    run_sandbox(&cli, &["rm", "quick"], &[]);
}

#[test]
fn ui_sandbox_generates_tmux_conf_pointing_only_at_sandbox() {
    let cli = Cli::with_plugins(&["sandbox", "ui"]);
    let created = run_sandbox(&cli, &["create", "uitest", "--installed"], &[]);
    let ui_dir = PathBuf::from(created.trim());
    let tmux_conf = std::fs::read_to_string(ui_dir.join("data/tmux.conf")).unwrap();
    assert!(
        tmux_conf.contains(&format!(
            "set -g @tx-data \"{}\"",
            ui_dir.join("data").display()
        )),
        "{tmux_conf}"
    );
    assert!(
        !tmux_conf.contains(&cli.state().to_string_lossy().into_owned()),
        "sandbox tmux.conf must never reference the live state dir:\n{tmux_conf}"
    );
    assert!(
        tmux_conf.contains(&format!(
            "source-file -q \"{}\"",
            ui_dir.join("config/tmux.conf").display()
        )),
        "{tmux_conf}"
    );
    run_sandbox(&cli, &["rm", "uitest"], &[]);
}
