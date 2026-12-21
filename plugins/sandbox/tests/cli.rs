//! End-to-end tests for the `sandbox` plugin: `tx sandbox create <name>` bootstraps the standard
//! XDG directories for `TX_APPNAME=<name>`, and both humans and agents then interact with it via
//! plain `TX_APPNAME=<name> tx ...` with zero wrapper, zero live leakage, zero copied remotes,
//! worktree binary overlay, and isolated engine config homes.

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

fn run_sandbox(cli: &Cli, args: &[&str], extra_env: &[(&str, &str)]) -> String {
    let xdg = xdg_env(cli);
    let mut full_args = vec!["sandbox"];
    full_args.extend_from_slice(args);
    let mut env: Vec<(&str, &str)> = xdg
        .iter()
        .map(|(key, value)| (*key, value.to_str().unwrap()))
        .collect();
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

/// Runs plain `TX_APPNAME=<name> tx <args...>` directly (no `tx sandbox` wrapper!) from an
/// environment that still carries inherited live `tx-ide` variables.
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

#[test]
fn plain_tx_appname_works_directly_from_live_agent_env_with_full_isolation() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins(&["sandbox"]);

    let live_env = [
        ("TX_ORIGIN_APPNAME", "tx-ide"),
        ("TX_APPNAME", "tx-ide"),
        ("TX_SESSION_ID", "00000000-0000-4000-8000-000000000099"),
        ("TMUX", "/tmp/fake-live.sock,123,0"),
    ];

    let data_dir = PathBuf::from(
        run_sandbox(
            &cli,
            &["create", "alpha", "--installed", "--fake-engine"],
            &live_env,
        )
        .trim()
        .to_owned(),
    );
    let xdg = cli.dir.path().join("xdg");
    assert_eq!(data_dir, xdg.join("data/alpha"));
    assert!(xdg.join("state/alpha/sandbox.json").is_file());
    assert!(xdg.join("data/alpha/update-version").is_file());
    assert!(xdg.join("config/alpha/tmux.conf").is_file());
    assert!(xdg.join("data/alpha/repos/scratch/.git").is_dir());

    // Use plain `TX_APPNAME=alpha tx ...` directly — no `tx sandbox` wrapper!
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

    // Live core must have zero agents.
    let live_agents: serde_json::Value = serde_json::from_str(&cli.ok(&["ls", "--json"])).unwrap();
    assert!(live_agents.as_array().unwrap().is_empty(), "{live_agents}");

    // Sandbox sees its own agent, and the agent's env belongs strictly to `alpha`.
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

    // `ls --json` reports `alpha` running with 1 agent.
    let listed: serde_json::Value =
        serde_json::from_str(&run_sandbox(&cli, &["ls", "--json"], &live_env)).unwrap();
    let rows = listed.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "alpha");
    assert_eq!(rows[0]["running"], true);
    assert_eq!(rows[0]["agents"], 1);

    // `stop` stops the server but preserves files on disk.
    run_sandbox(&cli, &["stop", "alpha"], &live_env);
    assert!(xdg.join("state/alpha/sandbox.json").is_file());
    let after_stop: serde_json::Value =
        serde_json::from_str(&run_sandbox(&cli, &["ls", "--json"], &live_env)).unwrap();
    assert_eq!(after_stop[0]["running"], false);

    // `rm` removes all five XDG directories for `alpha`.
    run_sandbox(&cli, &["rm", "alpha"], &live_env);
    assert!(!xdg.join("config/alpha").exists());
    assert!(!xdg.join("data/alpha").exists());
    assert!(!xdg.join("state/alpha").exists());
    assert!(!xdg.join("cache/alpha").exists());
    assert!(!cli.dir.path().join("run/alpha").exists());
}

#[test]
fn two_sandboxes_do_not_pollute_each_other() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins(&["sandbox"]);

    let one_data = PathBuf::from(
        run_sandbox(&cli, &["create", "one", "--installed", "--fake-engine"], &[])
            .trim()
            .to_owned(),
    );
    let two_data = PathBuf::from(
        run_sandbox(&cli, &["create", "two", "--installed", "--fake-engine"], &[])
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

    run_sandbox(&cli, &["stop", "one"], &[]);
    let two_ls: serde_json::Value =
        serde_json::from_str(&run_as_appname(&cli, "two", &["ls", "--json"], &[])).unwrap();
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

    run_sandbox(&cli, &["create", "safe", "--installed"], &[]);
    let xdg = cli.dir.path().join("xdg");
    let safe_config =
        tx_core::host::user_config::load(&xdg.join("config/safe/config.yaml")).unwrap();
    assert!(safe_config.remotes.is_empty(), "{:?}", safe_config.remotes);

    run_sandbox(&cli, &["create", "copied", "--installed", "--copy-config"], &[]);
    let copied_config =
        tx_core::host::user_config::load(&xdg.join("config/copied/config.yaml")).unwrap();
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
fn engine_homes_are_isolated_via_config_yaml_even_under_plain_tx_appname() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins(&["sandbox"]);

    let shipped_root = &cli.plugin_dirs[0];
    tx_tests::write_plugin(
        shipped_root,
        "engine-synth",
        "api: 1\nid: engine-synth\ndescription: Synthetic engine.\n\
         engine:\n  kind: synth\n  bin: synth-bin\n  config_dir_env: SYNTH_ENGINE_HOME\n",
        &[("synth-bin", "exit 0")],
    );

    let iso_data = PathBuf::from(
        run_sandbox(&cli, &["create", "iso", "--installed", "--fake-engine"], &[])
            .trim()
            .to_owned(),
    );
    let expected_home = cli.dir.path().join("xdg/state/iso/engines/synth");

    // Plain `TX_APPNAME=iso tx create ...` automatically injects SYNTH_ENGINE_HOME from config.yaml!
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

    // With `--engine-homes host`, config.yaml has no SYNTH_ENGINE_HOME override.
    run_sandbox(
        &cli,
        &["create", "hostmode", "--installed", "--engine-homes", "host"],
        &[],
    );
    let host_config =
        tx_core::host::user_config::load(&cli.dir.path().join("xdg/config/hostmode/config.yaml"))
            .unwrap();
    assert!(!host_config.env.contains_key("SYNTH_ENGINE_HOME"));

    run_sandbox(&cli, &["rm", "iso"], &[]);
    run_sandbox(&cli, &["rm", "hostmode"], &[]);
}

#[test]
fn worktree_overlay_uses_built_binaries_and_clone_strips_origin() {
    let cli = Cli::with_plugins(&["sandbox"]);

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
    assert_eq!(run_as_appname(&cli, "dev", &["hello"], &[]).trim(), "overlaid-v1");

    let listed: serde_json::Value =
        serde_json::from_str(&run_sandbox(&cli, &["ls", "--json"], &[])).unwrap();
    assert_eq!(listed[0]["overlaid_bins"], serde_json::json!(["tx-hello"]));

    // Updating the overlaid binary in target/debug takes effect immediately via symlink.
    std::fs::write(&binary, "#!/bin/sh\necho overlaid-v2\n").unwrap();
    assert_eq!(run_as_appname(&cli, "dev", &["hello"], &[]).trim(), "overlaid-v2");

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
fn ui_sandbox_generates_tmux_conf_pointing_only_at_sandbox() {
    let cli = Cli::with_plugins(&["sandbox", "ui"]);
    let data_dir = PathBuf::from(
        run_sandbox(&cli, &["create", "uitest", "--installed"], &[])
            .trim()
            .to_owned(),
    );
    let tmux_conf = std::fs::read_to_string(data_dir.join("tmux.conf")).unwrap();
    assert!(
        tmux_conf.contains(&format!("set -g @tx-data \"{}\"", data_dir.display())),
        "{tmux_conf}"
    );
    assert!(
        !tmux_conf.contains(&cli.state().to_string_lossy().into_owned()),
        "sandbox tmux.conf must never reference the live state dir:\n{tmux_conf}"
    );
    assert!(
        tmux_conf.contains(&format!(
            "source-file -q \"{}\"",
            cli.dir.path().join("xdg/config/uitest/tmux.conf").display()
        )),
        "{tmux_conf}"
    );
    run_sandbox(&cli, &["rm", "uitest"], &[]);
}

#[test]
fn refuses_to_touch_live_tx_ide() {
    let cli = Cli::with_plugins(&["sandbox"]);
    let xdg = xdg_env(&cli);
    let env: Vec<(&str, &str)> = xdg
        .iter()
        .map(|(key, value)| (*key, value.to_str().unwrap()))
        .collect();
    for verb in ["create", "stop", "rm"] {
        let output = cli.run(&["sandbox", verb, "tx-ide"], &env, "");
        assert_eq!(output.status.code(), Some(2), "{verb}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("cannot use \"tx-ide\""),
            "{verb}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn assistant_is_disabled_by_default_and_exec_scrubs_inherited_env() {
    let cli = Cli::with_plugins(&["sandbox"]);
    // Install a stub `assistant` plugin in the live plugin root so the sandbox sees it.
    tx_tests::write_plugin(
        &cli.plugin_dirs[0],
        "assistant",
        "api: 1\nid: assistant\ndescription: Stub assistant.\n",
        &[],
    );

    run_sandbox(&cli, &["create", "noassist", "--installed"], &[]);
    let config =
        tx_core::host::user_config::load(&cli.dir.path().join("xdg/config/noassist/config.yaml"))
            .unwrap();
    let entries = tx_core::host::user_config::entries(&config.plugins);
    assert!(
        !entries["assistant"].enabled,
        "assistant should be disabled by default in sandboxes"
    );

    // `tx sandbox exec` scrubs inherited live TX_* variables even without TX_ORIGIN_APPNAME
    // (protecting un-rebased worktree binaries).
    let live_without_origin = [
        ("TX_APPNAME", "tx-ide"),
        ("TX_SESSION_ID", "00000000-0000-4000-8000-000000000099"),
        ("TMUX", "/tmp/fake-live.sock,123,0"),
    ];
    let config_path = run_sandbox(
        &cli,
        &["exec", "noassist", "--", "config", "--path"],
        &live_without_origin,
    );
    assert_eq!(
        PathBuf::from(config_path.trim()),
        cli.dir.path().join("xdg/config/noassist/config.yaml")
    );

    run_sandbox(&cli, &["rm", "noassist"], &[]);
}
