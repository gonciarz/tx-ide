//! The ui plugin through the binary: its updater (`tx update`) and `ui attach`.

mod common_cli;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common_cli::Cli;

impl Cli {
    fn conf(&self) -> PathBuf {
        self.state().join("tmux.conf")
    }
    fn tmux_with_conf(&self, args: &[&str]) -> Output {
        Command::new("tmux")
            .arg("-S")
            .arg(self.sock())
            .arg("-f")
            .arg(self.conf())
            .args(args)
            .env_remove("TMUX")
            .output()
            .unwrap()
    }
}

fn exe() -> PathBuf {
    std::fs::canonicalize(env!("CARGO_BIN_EXE_tx")).unwrap()
}

/// Every default key, as the updater hands them to the fragments: fragment order (`ui` first,
/// then by name), then each plugin's settings order.
const DEFAULT_KEYS: &str = "set -g @tx-key-ui-send_prefix 'C-a'\n\
     set -g @tx-key-ui-split_right '|'\n\
     set -g @tx-key-ui-split_below '-'\n\
     set -g @tx-key-ui-views 's'\n\
     set -g @tx-key-ui-pane_left 'C-h'\n\
     set -g @tx-key-ui-pane_down 'C-j'\n\
     set -g @tx-key-ui-pane_up 'C-k'\n\
     set -g @tx-key-ui-pane_right 'C-l'\n\
     set -g @tx-key-ui-scroll_up 'C-u'\n\
     set -g @tx-key-ui-scroll_down 'C-d'\n\
     set -g @tx-key-ui-window_next 'C-Tab'\n\
     set -g @tx-key-ui-window_previous 'C-S-Tab'\n\
     set -g @tx-key-ui-select_pane 'M-'\n\
     set -g @tx-key-artifacts-menu 'a'\n\
     set -g @tx-key-assistant-ask '/'\n\
     set -g @tx-key-attention-next 'Space'\n\
     set -g @tx-key-board-open 'b'\n\
     set -g @tx-key-chat-fork 'f'\n\
     set -g @tx-key-edit-edit 'e'\n\
     set -g @tx-key-graph-open 'g'\n\
     set -g @tx-key-home-open 'm'\n\
     set -g @tx-key-keymap-open '?'\n\
     set -g @tx-key-kill-kill 'X'\n\
     set -g @tx-key-labels-sessions 'S'\n\
     set -g @tx-key-nuke-nuke 'Q'\n\
     set -g @tx-key-picker-open 't'\n\
     set -g @tx-key-spawn-new_agent 'n'\n\
     set -g @tx-key-switch-open 'P'\n\
     set -g @tx-key-timeline-open 'T'\n\
     set -g @tx-key-tune-open 'u'\n\
     set -g @tx-key-usage-open 'U'\n";

/// The composed conf. The config and data directories are one here, so `<config>/tmux.conf` is
/// this file and is not sourced into itself.
fn expected_conf(cli: &Cli) -> String {
    let state = cli.state();
    let state = state.display();
    format!(
        "# tx-core server config, written by `tx update`. Re-run to update.\n\
         set -s exit-empty on\n\
         set -g history-limit 10000\n\
         set -g detach-on-destroy on\n\
         set -g @tx-bin \"{exe}\"\n\
         set -g @tx-data \"{state}\"\n\
         set -g @tx-arguments \"{arguments}\"\n\
         set-environment -g TX_BIN \"{exe}\"\n\
         {DEFAULT_KEYS}\
         source-file \"{state}/conf/tmux.conf\"\n\
         source-file \"{state}/conf/theme.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/ui.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/artifacts.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/assistant.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/attention.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/board.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/chat.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/edit.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/graph.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/home.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/keymap.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/kill.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/labels.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/nuke.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/picker.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/spawn.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/switch.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/timeline.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/tune.tmux\"\n\
         run-shell \"/usr/bin/env bash {state}/keys/usage.tmux\"\n",
        exe = exe().display(),
        arguments = cli.arguments(),
    )
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o111 != 0
}

fn installed(cli: &Cli) -> String {
    std::fs::read_to_string(cli.state().join("keys/.installed")).unwrap()
}

/// Starts the server from the installed conf and waits until every key fragment has run.
fn start_server(cli: &Cli) {
    assert!(
        cli.tmux_with_conf(&["new-session", "-d", "-s", "probe", "sleep", "60"])
            .status
            .success()
    );
    assert!(
        cli.wait_for(5, || {
            cli.tmux_out(&["list-keys", "-T", "prefix", "t"])
                .contains("pick")
                && cli
                    .tmux_out(&["list-keys", "-T", "prefix", "X"])
                    .contains("kill")
                && cli
                    .tmux_out(&["list-keys", "-T", "prefix", "e"])
                    .contains("edit")
                && cli
                    .tmux_out(&["list-keys", "-T", "prefix", "S"])
                    .contains("_relabel")
                && cli
                    .tmux_out(&["list-keys", "-T", "prefix", "n"])
                    .contains("tmux-new-agent")
                && cli
                    .tmux_out(&["list-keys", "-T", "prefix", "a"])
                    .contains("tmux-artifact-menu")
                && cli
                    .tmux_out(&["list-keys", "-T", "prefix", "T"])
                    .contains("_timeline-open")
                && cli
                    .tmux_out(&["list-keys", "-T", "prefix", "m"])
                    .contains("_home-open")
                && cli
                    .tmux_out(&["show-option", "-gv", "pane-border-format"])
                    .contains("_pane-label")
        }),
        "fragments never loaded"
    );
}

/// What `tx update` prints when no update step is pending and only `ui` prints: the ui
/// updater's lines, each prefixed with the plugin id.
fn updated(ui_lines: &[&str]) -> String {
    let mut out = format!(
        "update steps are at {}: nothing pending\n",
        tx_core::updates::latest()
    );
    for line in ui_lines {
        out.push_str(&format!("ui: {line}\n"));
    }
    out
}

fn config_disabling(id: &str) -> String {
    format!("plugins:\n  {id}: {{ enabled: false }}\n")
}

/// The one row of `ui` in `tx plugins --json`.
fn ui_row(cli: &Cli) -> serde_json::Value {
    let rows: serde_json::Value = serde_json::from_str(&cli.ok(&["plugins", "--json"])).unwrap();
    let found: Vec<&serde_json::Value> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["id"] == "ui")
        .collect();
    assert_eq!(found.len(), 1, "{rows}");
    found[0].clone()
}

/// What `tx help` says of the plugin's verbs, in its order (by name): the same lines whichever
/// way the plugin runs.
const HELP_LINES: [&str; 3] = [
    "  _resource NAME   print a plugin resource (internal)",
    "  ui view <attach|ls|open|close> | message <agent> | artifacts <agent>   manage views, messages and artifacts",
    "  view ls | open NAME | attach [NAME] | close NAME   manage terminal layouts (prefix+s)",
];

/// The lines of `tx help` that start with one of the plugin's verbs.
fn help_lines(cli: &Cli) -> Vec<String> {
    cli.ok(&["help"])
        .lines()
        .filter(|line| {
            ["  ui ", "  _resource ", "  view "]
                .iter()
                .any(|prefix| line.starts_with(prefix))
        })
        .map(str::to_owned)
        .collect()
}

/// `tx <args>` with the plugin programs it starts traced: its output, and the trace.
fn traced(cli: &Cli, args: &[&str]) -> (String, String) {
    let trace = cli.dir.path().join("trace");
    let _ = std::fs::remove_file(&trace);
    let output = cli.run(args, &[("TX_PLUGIN_TRACE", trace.to_str().unwrap())], "");
    assert!(
        output.status.success(),
        "tx {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        std::fs::read_to_string(&trace).unwrap_or_default(),
    )
}

#[test]
fn the_ui_bundle_is_the_shipped_plugin_and_its_verbs_and_updater_are_its_program() {
    let cli = Cli::new();
    let bundle = common_cli::shipped().join("ui");
    let program = bundle.join("bin/tx-ui");
    let row = ui_row(&cli);
    assert_eq!(row["origin"], "shipped");
    assert_eq!(row["directory"], bundle.to_str().unwrap());
    assert_eq!(row["tier"], "ui");
    assert_eq!(row["requires"], serde_json::json!([]));
    assert_eq!(row["needs"], serde_json::json!(["tmux"]));
    assert_eq!(
        row["verbs"],
        serde_json::json!([
            "ui",
            "view",
            "_resource",
            "_theme-apply",
            "_show-session",
            "_attach-to-pane",
            "_refresh-screen-tags",
            "_focus-adjacent-screen",
            "_show",
            "_attach-into",
            "_screen"
        ])
    );
    assert_eq!(help_lines(&cli), HELP_LINES);
    // A verb is the program, once; so is the updater.
    let (listed, trace) = traced(&cli, &["ui", "view", "ls"]);
    assert_eq!(listed, "");
    assert_eq!(trace, format!("verb\tui\t{}\n", program.display()));
    let (out, trace) = traced(&cli, &["update"]);
    assert_eq!(out, updated(&[&cli.conf().display().to_string()]));
    assert_eq!(trace, format!("update\tui\t{}\n", program.display()));
    assert_eq!(
        std::fs::read_to_string(cli.conf()).unwrap(),
        expected_conf(&cli),
        "the program names the tx binary, not itself"
    );
}

#[test]
fn update_materialises_resources() {
    let cli = Cli::new();
    let out = cli.ok(&["update"]);
    assert_eq!(out, updated(&[&cli.conf().display().to_string()]));
    let state = cli.state();
    for script in [
        "tmux-kill-tx-session",
        "tmux-edit-tx-session",
        "tmux-nav",
        "tmux-system-resources",
        "tmux-new-agent",
        "tmux-artifact-menu",
    ] {
        let path = state.join("bin").join(script);
        assert!(path.is_file(), "{path:?}");
        assert!(is_executable(&path), "{path:?}");
    }
    for id in [
        "ui",
        "picker",
        "edit",
        "kill",
        "labels",
        "spawn",
        "artifacts",
        "timeline",
        "graph",
        "home",
    ] {
        let path = state.join(format!("keys/{id}.tmux"));
        assert!(path.is_file(), "{path:?}");
        assert!(is_executable(&path), "{path:?}");
    }
    assert!(state.join("conf/tmux.conf").is_file());
    for role in [
        "harness/roles/COMMON.md",
        "harness/agents/developer.md",
        "harness/agents/layout-author.md",
        "harness/roles/TX-ASSISTANT.md",
        "harness/skills/tx-sessions/SKILL.md",
        "harness/skills/tx-tune/SKILL.md",
        "harness/mcp.json",
    ] {
        let path = state.join(role);
        assert!(path.is_file(), "{path:?}");
        assert!(!is_executable(&path), "{path:?}");
    }
    assert_eq!(
        std::fs::read_to_string(cli.conf()).unwrap(),
        expected_conf(&cli)
    );
    let installed = installed(&cli);
    for (id, keys) in [
        ("labels", "keys=S"),
        ("kill", "keys=X"),
        ("picker", "keys=t"),
        ("edit", "keys=e"),
        ("spawn", "keys=n"),
        ("artifacts", "keys=a"),
        ("timeline", "keys=T"),
        ("tune", "keys=u"),
        ("graph", "keys=g"),
        ("usage", "keys=U"),
        ("home", "keys=m"),
        ("board", "keys=b"),
        ("switch", "keys=P"),
        ("keymap", "keys=?"),
        ("attention", "keys=Space"),
    ] {
        assert!(
            installed
                .lines()
                .any(|line| line.starts_with(&format!("{id}\t{keys}"))),
            "{id}: {installed:?}"
        );
    }
    assert!(installed.lines().any(|line| line.starts_with("ui\t")));
    // Every key a plugin's table binds is declared by its fragment, so a reload can unbind it.
    for line in DEFAULT_KEYS.lines() {
        let (option, key) = line
            .trim()
            .strip_prefix("set -g @tx-key-")
            .unwrap()
            .split_once(' ')
            .unwrap();
        let key = key.trim_matches('\'');
        let (id, _) = option.split_once('-').unwrap();
        let record = installed
            .lines()
            .find(|line| line.starts_with(&format!("{id}\t")))
            .unwrap();
        let bound: Vec<&str> = record
            .split('\t')
            .filter_map(|field| field.strip_prefix("keys=").or(field.strip_prefix("root=")))
            .flat_map(str::split_whitespace)
            .collect();
        let first = if tx_core::keys::is_modifiers(key) {
            format!("{key}1")
        } else {
            key.to_owned()
        };
        assert!(bound.contains(&first.as_str()), "{option}: {record:?}");
    }
}

#[test]
fn update_deletes_files_no_plugin_provides() {
    let cli = Cli::new();
    cli.ok(&["update"]);
    let stale = [
        cli.state().join("bin/old-script"),
        cli.state().join("keys/old.tmux"),
        cli.state().join("conf/old.conf"),
        cli.state().join("harness/roles/OLD.md"),
    ];
    for path in &stale {
        std::fs::write(path, "x").unwrap();
    }
    cli.ok(&["update"]);
    for path in &stale {
        assert!(!path.exists(), "{path:?}");
    }
    assert!(cli.state().join("keys/.installed").is_file());
}

#[test]
fn prune_removes_a_symlink_but_never_follows_it() {
    let cli = Cli::new();
    cli.ok(&["update"]);
    let victim = cli.dir.path().join("victim-dir");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("precious"), "x").unwrap();
    let link = cli.state().join("bin/link");
    std::os::unix::fs::symlink(&victim, &link).unwrap();
    cli.ok(&["update"]);
    assert!(victim.join("precious").is_file());
    assert!(link.symlink_metadata().is_err(), "link is gone");
}

/// `tx update` itself refuses, before a byte is written and before the updaters: none of them
/// runs on resources that were not published.
#[test]
fn a_symlinked_kind_directory_is_refused() {
    let cli = Cli::new();
    cli.ok(&["update"]);
    std::fs::remove_file(cli.conf()).unwrap();
    let victim = cli.dir.path().join("victim-dir");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("precious"), "x").unwrap();
    let keys = cli.state().join("keys");
    std::fs::remove_dir_all(&keys).unwrap();
    std::os::unix::fs::symlink(&victim, &keys).unwrap();
    let output = cli.run(&["update"], &[], "");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "tx: update: {} is a symlink; refusing to prune\n",
            keys.display()
        )
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "update steps are at {}: nothing pending\n",
            tx_core::updates::latest()
        ),
        "no updater ran"
    );
    // Opening the core wrote its default config: not the IDE's.
    let conf = std::fs::read_to_string(cli.conf()).unwrap_or_default();
    assert!(!conf.contains("@tx-bin"), "{conf:?}");
    assert!(victim.join("precious").is_file());
    assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 1);
}

#[test]
fn ui_install_is_gone() {
    let cli = Cli::new();
    assert!(
        cli.fails(&["ui", "install"], 2)
            .starts_with("usage: tx ui view")
    );
    cli.fails(&["update", "x"], 2);
    let conf = std::fs::read_to_string(cli.conf()).unwrap_or_default();
    assert!(!conf.contains("@tx-bin"), "{conf:?}");
}

#[test]
fn update_fragment_loads() {
    require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    start_server(&cli);
    let bound = |table: &str, key: &str| cli.tmux_out(&["list-keys", "-T", table, key]);
    assert!(bound("prefix", "t").contains("pick"));
    assert!(bound("prefix", "X").contains("tmux-kill-tx-session"));
    assert!(bound("prefix", "e").contains("tmux-edit-tx-session"));
    assert!(bound("prefix", "s").contains("_switch-views"));
    assert!(bound("prefix", "S").contains("_relabel"));
    assert!(bound("root", "C-h").contains("tmux-nav"));
    let format = cli.tmux_out(&["show-option", "-gv", "pane-border-format"]);
    assert!(format.contains("_pane-label"), "{format:?}");
    assert!(
        format.contains("/tx-labels "),
        "the label runs the plugin's program directly: {format:?}"
    );
    assert!(
        cli.tmux_out(&["show-option", "-gv", "status-right"])
            .contains("tmux-system-resources")
    );
    assert_eq!(
        cli.tmux_out(&["show-option", "-gv", "@tx-bin"]),
        exe().to_str().unwrap()
    );
    assert_eq!(
        cli.tmux_out(&["show-option", "-gv", "@tx-data"]),
        cli.state().to_str().unwrap()
    );
    assert_eq!(
        cli.tmux_out(&["show-option", "-gv", "@tx-arguments"]),
        cli.arguments()
    );
    // What a plugin program started by a key, a popup or a pane runs `tx` with.
    assert_eq!(
        cli.tmux_out(&["show-environment", "-g", "TX_BIN"]),
        format!("TX_BIN={}", exe().display())
    );
    assert!(bound("prefix", "n").contains("tmux-new-agent"));
    assert!(bound("prefix", "a").contains("tmux-artifact-menu"));
    assert!(bound("prefix", "T").contains("_timeline-open"));
    assert!(bound("prefix", "m").contains("_home-open"));
    assert_eq!(cli.tmux_out(&["show-option", "-gv", "prefix"]), "C-a");
    assert!(bound("prefix", "C-a").contains("send-prefix"));
    assert!(bound("prefix", "C-b").is_empty());
    for (key, direction) in [("|", "-h"), ("-", "-v")] {
        let binding = bound("prefix", key);
        assert!(
            binding.contains(&format!("split-window {direction}")),
            "{binding}"
        );
        assert!(binding.contains("#{pane_current_path}"), "{binding}");
    }
    for key in ["%", "\""] {
        assert!(bound("prefix", key).contains("split-window"));
    }
    assert!(bound("prefix", "l").contains("last-window"));
    assert!(bound("prefix", "M-1").contains("select-layout"));
    assert_eq!(
        cli.tmux_out(&["show-option", "-gv", "@tx-key-picker-open"]),
        "t"
    );
    assert!(bound("root", "C-h").contains("tmux-nav"));
    assert!(bound("prefix", "C-h").contains("send-prefix"));
    assert!(bound("root", "C-u").contains("PageUp"));
    assert!(bound("root", "C-Tab").contains("next-window"));
    assert!(bound("root", "C-S-Tab").contains("previous-window"));
    assert!(bound("root", "M-9").contains("select-pane -t 9"));
    assert!(bound("prefix", "/").contains("tx-assistant"));
    assert!(bound("prefix", "f").contains("tmux-fork-tx-session"));
    assert!(bound("prefix", "g").contains("_graph-open"));
    assert!(bound("prefix", "Space").contains("attention next"));
    assert!(bound("prefix", "?").contains("keymap"));
    assert!(bound("prefix", "a").contains("send-prefix"));
    let notes = cli.tmux_out(&["list-keys", "-N", "-T", "prefix"]);
    for note in [
        "Find an agent or other process",
        "Agents waiting for you",
        "Show the shortcuts",
        "Artifacts of this session",
        "Send C-h to the program",
        "Send the prefix to the program",
        "Split side by side",
        "Split top and bottom",
    ] {
        assert!(notes.contains(note), "{note}: {notes}");
    }
    let ui = installed(&cli)
        .lines()
        .find(|line| line.starts_with("ui\t"))
        .unwrap()
        .to_owned();
    assert!(
        ui.starts_with(
            "ui\tkeys=C-a | - s C-h C-j C-k C-l\troot=C-h C-j C-k C-l C-u C-d C-Tab C-S-Tab M-1 "
        ),
        "{ui:?}"
    );
    cli.tmux(&["kill-server"]);
}

#[test]
fn fragments_do_nothing_outside_an_installed_server() {
    require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    let other = cli.outer_sock();
    let on_other = |args: &[&str]| {
        Command::new("tmux")
            .arg("-S")
            .arg(&other)
            .args(["-f", "/dev/null"])
            .args(args)
            .env_remove("TMUX")
            .output()
            .unwrap()
    };
    assert!(
        on_other(&["new-session", "-d", "-s", "other", "sleep", "60"])
            .status
            .success()
    );
    for id in [
        "ui",
        "labels",
        "kill",
        "picker",
        "edit",
        "spawn",
        "artifacts",
        "timeline",
        "graph",
        "home",
    ] {
        let output = Command::new(cli.state().join(format!("keys/{id}.tmux")))
            .env("TMUX", format!("{},1,0", other.display()))
            .output()
            .unwrap();
        assert!(output.status.success(), "{id}: {output:?}");
    }
    let bound = on_other(&["list-keys", "-T", "prefix", "X"]);
    let root = on_other(&["list-keys", "-T", "root", "C-h"]);
    on_other(&["kill-server"]);
    assert!(bound.stdout.is_empty(), "{bound:?}");
    assert!(root.stdout.is_empty(), "{root:?}");
}

#[test]
fn disabling_kill_removes_its_key_on_reload() {
    require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    start_server(&cli);
    cli.write_yaml(&config_disabling("kill"));
    let out = cli.ok(&["update"]);
    assert_eq!(
        out,
        updated(&[&cli.conf().display().to_string(), "reloaded"])
    );
    let kill = cli.tmux_out(&["list-keys", "-T", "prefix", "X"]);
    assert!(!kill.contains("tmux-kill-tx-session"), "{kill:?}");
    assert!(!cli.state().join("keys/kill.tmux").exists());
    assert!(!cli.state().join("bin/tmux-kill-tx-session").exists());
    assert!(
        !installed(&cli)
            .lines()
            .any(|line| line.starts_with("kill\t"))
    );
    assert!(
        !std::fs::read_to_string(cli.conf())
            .unwrap()
            .contains("kill")
    );
    // The others survive the reload.
    assert!(cli.wait_for(5, || {
        cli.tmux_out(&["list-keys", "-T", "prefix", "t"])
            .contains("pick")
    }));
    assert!(
        cli.tmux_out(&["list-keys", "-T", "prefix", "e"])
            .contains("tmux-edit-tx-session")
    );
}

/// A key fragment an installed plugin publishes is run like a shipped one, and its key goes
/// when the plugin is disabled.
#[test]
fn an_installed_plugins_key_is_bound_and_unbound_on_reload() {
    require_tmux!();
    let cli = Cli::new();
    let hello = cli.plugin(
        "hello",
        "api: 1\nid: hello\ndescription: A key.\nresources:\n  - keys/hello.tmux\n",
        &[],
    );
    std::fs::create_dir_all(hello.join("keys")).unwrap();
    std::fs::write(
        hello.join("keys/hello.tmux"),
        "#!/usr/bin/env bash\n# keys: H\ntmux bind H display-message hello\n",
    )
    .unwrap();
    cli.ok(&["update"]);
    let line = format!(
        "run-shell \"/usr/bin/env bash {}/keys/hello.tmux\"\n",
        cli.state().display()
    );
    assert!(std::fs::read_to_string(cli.conf()).unwrap().contains(&line));
    assert!(installed(&cli).contains("hello\tkeys=H\t"));
    start_server(&cli);
    let bound = || cli.tmux_out(&["list-keys", "-T", "prefix", "H"]);
    assert!(
        cli.wait_for(5, || bound().contains("display-message hello")),
        "{:?}",
        bound()
    );

    cli.write_yaml(&config_disabling("hello"));
    let out = cli.ok(&["update"]);
    assert_eq!(
        out,
        updated(&[&cli.conf().display().to_string(), "reloaded"])
    );
    assert!(!bound().contains("display-message hello"), "{:?}", bound());
    assert!(!cli.state().join("keys/hello.tmux").exists());
    assert!(
        !std::fs::read_to_string(cli.conf())
            .unwrap()
            .contains("hello")
    );
    assert!(!installed(&cli).contains("hello"));
}

#[test]
fn disabling_labels_unsets_border_format_on_reload() {
    require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    start_server(&cli);
    assert!(
        cli.tmux_out(&["show-hooks", "-g", "after-new-window"])
            .contains("@tx-view")
    );
    cli.write_yaml(&config_disabling("labels"));
    let out = cli.ok(&["update"]);
    assert!(out.contains("reloaded"), "{out:?}");
    assert!(!out.contains("legacy"), "{out:?}");
    let format = cli.tmux_out(&["show-option", "-gv", "pane-border-format"]);
    assert!(!format.contains("_pane-label"), "{format:?}");
    // An unset hook is listed by name only, with no command behind it.
    let hook = cli.tmux_out(&["show-hooks", "-g", "after-new-window"]);
    assert!(!hook.contains("@tx-view"), "{hook:?}");
    let relabel = cli.tmux_out(&["list-keys", "-T", "prefix", "S"]);
    assert!(!relabel.contains("_relabel"), "{relabel:?}");
    // The border look stays: it belongs to ui.
    assert_eq!(
        cli.tmux_out(&["show-option", "-gv", "pane-border-lines"]),
        "single"
    );
}

/// Dropping the labels key takes only the key: a new server still gets the pane-border labels
/// and the hook that turns borders on in views.
#[test]
fn unbinding_the_labels_key_keeps_the_border_labels() {
    require_tmux!();
    let cli = Cli::new();
    cli.write_yaml("plugins:\n  labels: { settings: { keys: { sessions: null } } }\n");
    cli.ok(&["update"]);
    assert!(
        cli.tmux_with_conf(&["new-session", "-d", "-s", "probe", "sleep", "60"])
            .status
            .success()
    );
    let format = || cli.tmux_out(&["show-option", "-gv", "pane-border-format"]);
    assert!(
        cli.wait_for(5, || format().contains("_pane-label")),
        "{:?}",
        format()
    );
    let hook = cli.tmux_out(&["show-hooks", "-g", "after-new-window"]);
    assert!(hook.contains("@tx-view"), "{hook:?}");
    let relabel = cli.tmux_out(&["list-keys", "-T", "prefix", "S"]);
    assert!(!relabel.contains("_relabel"), "{relabel:?}");
}

/// What a retire prints first, and what it adds when a server runs.
const RESET: &str = "tmux.conf reset to the core default";
const RESTART_HINT: &str = "restart the server to drop the rest of the IDE's look";

/// Disabling `ui` retires it: its `update` program is told to take the config back.
#[test]
fn disabling_ui_gives_the_config_back_to_core() {
    let cli = Cli::new();
    cli.ok(&["update"]);
    assert!(cli.state().join("keys/.installed").is_file());

    cli.write_yaml(&config_disabling("ui"));
    let (out, trace) = traced(&cli, &["update"]);
    assert_eq!(out, updated(&[RESET]), "no server runs: nothing to restart");
    assert_eq!(
        trace,
        format!(
            "update\tui\t{}\n",
            common_cli::shipped().join("ui/bin/tx-ui").display()
        ),
        "the retire is the plugin's update program"
    );
    assert_eq!(
        std::fs::read_to_string(cli.conf()).unwrap(),
        tx_core::core::DEFAULT_TMUX_CONF
    );
    assert!(!cli.state().join("keys/.installed").exists());
    // The ui's own resources went with the publish; the other plugins' are still there.
    assert!(!cli.state().join("conf/tmux.conf").exists());
    assert!(!cli.state().join("keys/ui.tmux").exists());
    assert!(cli.state().join("keys/kill.tmux").is_file());

    // Safe to repeat: nothing is left to take back, and a config edited since stays. (It keeps
    // tx's header: with one directory as config and data, a file without it is the user's own
    // tmux.conf, which `tx update` refuses to overwrite.)
    let edited = format!("{}, edited by hand\n", tx_core::core::TMUX_CONF_HEADER);
    std::fs::write(cli.conf(), &edited).unwrap();
    assert_eq!(cli.ok(&["update"]), updated(&[]));
    assert_eq!(std::fs::read_to_string(cli.conf()).unwrap(), edited);

    std::fs::remove_file(cli.state().join("config.yaml")).unwrap();
    assert_eq!(
        cli.ok(&["update"]),
        updated(&[&cli.conf().display().to_string()])
    );
    assert_eq!(
        std::fs::read_to_string(cli.conf()).unwrap(),
        expected_conf(&cli)
    );
    assert!(cli.state().join("keys/.installed").is_file());
}

/// In a running server a retire unbinds every key, unsets every option and removes every hook
/// the record lists, whichever plugin's fragment declared it: no config runs the fragments any
/// more.
#[test]
fn disabling_ui_takes_the_keys_out_of_a_running_server_and_enabling_it_brings_them_back() {
    require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    start_server(&cli);
    let bound = |key: &str| cli.tmux_out(&["list-keys", "-T", "prefix", key]);

    cli.write_yaml(&config_disabling("ui"));
    assert_eq!(cli.ok(&["update"]), updated(&[RESET, RESTART_HINT]));
    assert_eq!(
        std::fs::read_to_string(cli.conf()).unwrap(),
        tx_core::core::DEFAULT_TMUX_CONF
    );
    assert!(!cli.state().join("keys/.installed").exists());
    for (key, command) in [
        ("t", "pick"),
        ("m", "_home-open"),
        ("X", "tmux-kill-tx-session"),
        ("e", "tmux-edit-tx-session"),
        ("s", "_switch-views"),
        ("S", "_relabel"),
    ] {
        assert!(!bound(key).contains(command), "{key}: {:?}", bound(key));
    }
    let format = cli.tmux_out(&["show-option", "-gv", "pane-border-format"]);
    assert!(!format.contains("_pane-label"), "{format:?}");
    let hook = cli.tmux_out(&["show-hooks", "-g", "after-new-window"]);
    assert!(!hook.contains("@tx-view"), "{hook:?}");
    // The root keys the record lists went too.
    for key in ["C-h", "C-u", "C-Tab", "M-1"] {
        let root = cli.tmux_out(&["list-keys", "-T", "root", key]);
        assert!(root.is_empty(), "{key}: {root:?}");
    }
    // What the composed config's own first lines set went with the keys, the key options too.
    for option in [
        "@tx-bin",
        "@tx-data",
        "@tx-arguments",
        "@tx-key-picker-open",
        "@tx-key-ui-select_pane",
    ] {
        assert_eq!(
            cli.tmux_out(&["show-option", "-gqv", option]),
            "",
            "{option}"
        );
    }
    let environment = cli.tmux_out(&["show-environment", "-g"]);
    assert!(
        !environment.lines().any(|line| line.starts_with("TX_BIN=")),
        "{environment}"
    );
    // The rest of the look is the server's until it restarts.
    assert_eq!(
        cli.tmux_out(&["show-option", "-gv", "pane-border-lines"]),
        "single"
    );
    assert_eq!(cli.ok(&["update"]), updated(&[]), "retired once");

    // The server is a plain core server again: no hint about bindings that were never recorded,
    // which would be false here (every recorded one was removed).
    std::fs::remove_file(cli.state().join("config.yaml")).unwrap();
    assert_eq!(
        cli.ok(&["update"]),
        updated(&[&cli.conf().display().to_string(), "reloaded"])
    );
    assert!(
        cli.tmux_out(&["show-option", "-gqv", "@tx-bin"])
            .ends_with("/tx"),
        "the config names the tx binary again"
    );
    assert_eq!(
        std::fs::read_to_string(cli.conf()).unwrap(),
        expected_conf(&cli)
    );
    assert!(
        cli.wait_for(5, || {
            bound("t").contains("pick")
                && bound("m").contains("_home-open")
                && bound("X").contains("tmux-kill-tx-session")
                && cli
                    .tmux_out(&["show-option", "-gv", "pane-border-format"])
                    .contains("_pane-label")
        }),
        "the keys never came back"
    );
}

/// `tx` on the default plugin roots of `cli`'s directories (`<data>/shipped`, then
/// `<config>/plugins`), with nothing of the session the tests run in: the shipped plugins are
/// then what `tx update --bundles` laid out.
fn shipped_tx(cli: &Cli, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tx"));
    command
        .args(common_cli::directory_flags(&cli.state()))
        .args(args);
    for variable in [
        "TMUX",
        "TX_SESSION_ID",
        "TX_PLUGIN_PATH",
        "TX_PROFILE_PATH",
        "TX_SKILL_PATH",
        "TX_CONFIG_FILE",
        "TX_SESSION_ENV",
        "TX_PLUGIN_TRACE",
        "TX_PLUGIN_RETIRE",
    ] {
        command.env_remove(variable);
    }
    command.output().unwrap()
}

/// A shipped `ui` that leaves the selection is retired before its directory is removed.
#[test]
fn a_ui_that_left_the_selection_is_retired_before_it_is_removed() {
    let cli = Cli::new();
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let bundles = workspace.join("plugins");
    let binaries = Path::new(env!("CARGO_BIN_EXE_tx")).parent().unwrap();
    let update = || {
        let output = shipped_tx(
            &cli,
            &[
                "update",
                "--bundles",
                bundles.to_str().unwrap(),
                "--binaries",
                binaries.to_str().unwrap(),
                "--link",
            ],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let out = update();
    assert!(out.contains("shipped: ui\n"), "{out}");
    let shipped = cli.state().join("shipped");
    assert!(shipped.join("ui/plugin.yaml").exists());
    assert!(cli.state().join("keys/.installed").is_file());

    let others: Vec<String> = std::fs::read_dir(&bundles)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.path().join("plugin.yaml").is_file())
        .map(|entry| entry.file_name().into_string().unwrap())
        .filter(|id| id != "ui")
        .collect();
    std::fs::write(
        shipped.join(".selection"),
        serde_json::json!({ "preset": null, "plugins": others }).to_string(),
    )
    .unwrap();
    let out = update();
    assert!(
        out.starts_with(&format!("ui: {RESET}\nshipped: ui removed\n")),
        "{out}"
    );
    assert!(!shipped.join("ui").exists());
    // No `ui` is left to compose the config again: the core default stays.
    assert_eq!(
        out.lines().filter(|line| line.starts_with("ui: ")).count(),
        1,
        "{out}"
    );
    let conf = std::fs::read_to_string(cli.state().join("tmux.conf")).unwrap();
    assert!(
        conf.starts_with("# tx-core server config. Edit freely"),
        "{conf}"
    );
    let listed = shipped_tx(&cli, &["plugins"]);
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(
        !listed.lines().any(|row| row.starts_with("ui\t")),
        "{listed}"
    );
}

#[test]
fn legacy_hint_when_no_installed_file() {
    require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    start_server(&cli);
    let fresh = cli.ok(&["update"]);
    assert!(!fresh.contains("legacy"), "{fresh:?}");
    std::fs::remove_file(cli.state().join("keys/.installed")).unwrap();
    assert!(
        cli.tmux(&["set-option", "-g", "@tx-bin", exe().to_str().unwrap()])
            .status
            .success()
    );
    let out = cli.ok(&["update"]);
    assert_eq!(
        out,
        updated(&[
            &cli.conf().display().to_string(),
            "reloaded",
            "legacy bindings may remain; restart the server to drop them",
        ])
    );
    assert!(cli.state().join("keys/.installed").is_file());
}

#[test]
fn no_legacy_hint_when_the_server_never_loaded_an_install_conf() {
    require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    start_server(&cli);
    std::fs::remove_file(cli.state().join("keys/.installed")).unwrap();
    assert!(
        cli.tmux(&["set-option", "-gu", "@tx-bin"]).status.success(),
        "unset @tx-bin"
    );
    let out = cli.ok(&["update"]);
    assert_eq!(
        out,
        updated(&[&cli.conf().display().to_string(), "reloaded"])
    );
    assert!(cli.state().join("keys/.installed").is_file());
}

#[test]
fn reload_unbinds_a_key_a_fragment_stopped_declaring() {
    require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    start_server(&cli);
    assert!(
        cli.tmux(&["bind-key", "F12", "display-message", "bogus"])
            .status
            .success()
    );
    assert!(
        cli.tmux_out(&["list-keys", "-T", "prefix", "F12"])
            .contains("bogus")
    );
    let path = cli.state().join("keys/.installed");
    let text = installed(&cli);
    assert!(text.contains("kill\tkeys=X\t"), "{text:?}");
    std::fs::write(&path, text.replace("kill\tkeys=X\t", "kill\tkeys=X F12\t")).unwrap();
    let out = cli.ok(&["update"]);
    assert!(out.contains("reloaded"), "{out:?}");
    let f12 = cli.tmux_out(&["list-keys", "-T", "prefix", "F12"]);
    assert!(f12.is_empty(), "{f12:?}");
    assert!(
        installed(&cli).contains("kill\tkeys=X\t"),
        "{:?}",
        installed(&cli)
    );
    assert!(cli.wait_for(5, || {
        cli.tmux_out(&["list-keys", "-T", "prefix", "X"])
            .contains("tmux-kill-tx-session")
    }));
}

#[test]
fn no_reload_and_no_hint_without_a_server() {
    let cli = Cli::new();
    assert_eq!(
        cli.ok(&["update"]),
        updated(&[&cli.conf().display().to_string()])
    );
}

#[test]
fn resource_verb_prints_the_published_file_and_fails_on_unknown() {
    let cli = Cli::new();
    // Nothing is published before the first update.
    assert_eq!(
        cli.fails(&["_resource", "conf/tmux.conf"], 1),
        "tx _resource: no such resource: conf/tmux.conf\n"
    );
    cli.ok(&["update"]);
    let output = cli.run(&["_resource", "conf/tmux.conf"], &[], "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        output.stdout,
        include_bytes!("../../plugins/ui/conf/tmux.conf")
    );
    let output = cli.run(&["_resource", "bin/tmux-nav"], &[], "");
    assert!(output.stdout.starts_with(b"#!/usr/bin/env bash"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("@tx-ide-nav-keys"));
    // A role is published under `<data>/harness/roles`; another plugin's resource is printed as well.
    assert_eq!(
        cli.ok(&["_resource", "harness/roles/COMMON.md"]),
        std::fs::read_to_string(cli.state().join("harness/roles/COMMON.md")).unwrap()
    );
    assert!(
        cli.ok(&["_resource", "keys/kill.tmux"])
            .contains("tmux-kill-tx-session")
    );
    // Not a resource's name, or one nothing published: the config next to `keys/` stays out of
    // reach.
    for name in ["nope/x", "keys/nope.tmux", "tmux.conf", "keys/../tmux.conf"] {
        let output = cli.run(&["_resource", name], &[], "");
        assert_eq!(output.status.code(), Some(1), "{name}");
        assert!(output.stdout.is_empty(), "{name}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("tx _resource: no such resource: {name}\n")
        );
    }
    cli.fails(&["_resource"], 2);
    cli.write_yaml(&config_disabling("kill"));
    cli.ok(&["update"]);
    let stderr = cli.fails(&["_resource", "keys/kill.tmux"], 1);
    assert!(stderr.contains("no such resource"), "{stderr:?}");
}

#[test]
fn update_refuses_unsafe_paths() {
    let cli = Cli::new();
    let state = cli.dir.path().join("with space");
    let output = Command::new(env!("CARGO_BIN_EXE_tx"))
        .args(common_cli::directory_flags(&state))
        .args(common_cli::plugin_flags(&cli.plugin_dirs))
        .args(["update"])
        .env_remove("TMUX")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "tx: update: ui: path contains unsafe characters: {}\ntx: update: ui: exit 1\n",
            state.display()
        )
    );
    let conf = std::fs::read_to_string(state.join("tmux.conf")).unwrap_or_default();
    assert!(!conf.contains("@tx-bin"), "{conf:?}");
    // The resources are `tx update`'s own to publish, and no path of theirs goes into a config.
    assert!(state.join("harness/roles/COMMON.md").is_file());
    assert!(!state.join("keys/.installed").exists());
}

/// The shell every `ui attach` of this suite runs its panes with: one that reads no start-up file,
/// so the runner's own shell (and the user's files behind it) never takes part. tmux reports it
/// as `SUITE_SHELL_NAME`.
const SUITE_SHELL: &str = "/bin/dash";
const SUITE_SHELL_NAME: &str = "dash";

fn attach_command(cli: &Cli) -> String {
    format!(
        "env SHELL={SUITE_SHELL} {} {} ui attach",
        env!("CARGO_BIN_EXE_tx"),
        cli.arguments()
    )
}

#[test]
fn ui_attach_lands_in_a_view_home() {
    require_tmux!();
    let cli = Cli::new();
    cli.write_yaml(&config_disabling("assistant"));
    cli.create("a");
    cli.in_outer_pane(&attach_command(&cli));
    assert!(
        cli.wait_for(5, || cli.tmux_out(&[
            "list-clients",
            "-F",
            "#{client_session}"
        ]) == "home"),
        "no client attached to home"
    );
    let option = |name: &str| cli.tmux_out(&["show-options", "-vt", "=home:", name]);
    assert_eq!(option("@tx-view"), "1");
    assert_eq!(option("@tx-view-kind"), "home");
    assert_eq!(option("status"), "on");
    assert_eq!(
        cli.tmux_out(&["show-window-options", "-vt", "=home:", "pane-border-status"]),
        "top"
    );
    assert_eq!(
        cli.tmux_out(&["display-message", "-p", "-t", "=home:", "#{window_name}"]),
        "home"
    );
}

/// The home pane's screen: the floor's TUI, or whatever runs there.
/// A tmux server keeps the environment of the call that starts it, and every pane inherits it.
/// `tx ui attach` is that call, and as a bundle it is the program `tx-ui`, which holds
/// everything `tx` gave it: the core's coordinates, the roots the harness names for this one
/// command (`TX_PROFILE_PATH`, `TX_PLUGIN_PATH`), its own `TX_PLUGIN_*`. None of that becomes
/// the server's: it holds what the caller of `tx` held, and the `TX_BIN` the composed config
/// sets.
#[test]
fn the_server_ui_attach_starts_holds_what_the_caller_of_tx_held() {
    require_tmux!();
    // What reaches `tx` from the suite's own environment (the harness drops `TX_SESSION_ID`),
    // one more variable this caller holds, and the config's `TX_BIN`.
    let mut expected: Vec<String> = std::env::vars()
        .map(|(name, _)| name)
        .filter(|name| name.starts_with("TX_") && name != "TX_SESSION_ID")
        .chain(["TX_APPNAME".to_owned(), "TX_BIN".to_owned()])
        .collect();
    expected.sort_unstable();
    expected.dedup();
    let cli = Cli::new();
    cli.write_yaml(&config_disabling("assistant"));
    cli.ok(&["update"]);
    cli.run(
        &["ui", "attach"],
        &[
            ("SHELL", SUITE_SHELL),
            ("TMUX", "/tmp/not-the-core.sock,1,0"),
            ("TX_APPNAME", "tx-ide"),
        ],
        "",
    );
    assert!(cli.tmux(&["has-session", "-t", "=home"]).status.success());
    let mut held: Vec<String> = cli
        .tmux_out(&["show-environment", "-g"])
        .lines()
        .filter(|line| line.starts_with("TX_"))
        .map(|line| line.split('=').next().unwrap().to_owned())
        .collect();
    held.sort_unstable();
    assert_eq!(held, expected);
}

/// The home's pane as text. A backdrop's half-blocks read as blanks: it may paint one in the gap
/// between two words of the home's text.
fn home_pane(cli: &Cli) -> String {
    cli.tmux_out(&["capture-pane", "-p", "-t", "=home:"])
        .replace('▀', " ")
}

fn home_tui_shown(cli: &Cli) -> bool {
    let screen = home_pane(cli);
    screen.contains(" ended today") && screen.contains("enter attach")
}

#[test]
fn ui_attach_inside_another_tmux_says_its_prefix_wins() {
    require_tmux!();
    let cli = Cli::new();
    cli.write_yaml(&config_disabling("assistant"));
    let output = cli.run(
        &["ui", "attach"],
        &[
            ("SHELL", SUITE_SHELL),
            ("TMUX", "/tmp/not-the-core.sock,1,0"),
        ],
        "",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with(
            "tx ui attach: nesting inside another tmux (socket /tmp/not-the-core.sock); its prefix wins \u{2014} press the prefix twice to reach the IDE's keys\n"
        ),
        "{stderr:?}"
    );
    assert!(cli.tmux(&["has-session", "-t", "=home"]).status.success());
}

#[test]
fn ui_attach_inside_the_core_switches_the_client() {
    require_tmux!();
    let cli = Cli::new();
    cli.write_yaml(&config_disabling("assistant"));
    cli.create("other");
    cli.in_outer_pane(&format!(
        "TMUX= tmux -S {} attach -t =other",
        cli.sock().display()
    ));
    assert!(
        cli.wait_for(5, || cli.tmux_out(&[
            "list-clients",
            "-F",
            "#{client_session}"
        ]) == "other"),
        "client never attached"
    );
    let inside = format!("{},1,0", cli.sock().display());
    let output = cli.run(
        &["ui", "attach"],
        &[("SHELL", SUITE_SHELL), ("TMUX", &inside)],
        "",
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    assert_eq!(
        cli.tmux_out(&["list-clients", "-F", "#{client_session}"]),
        "home"
    );
    assert_eq!(
        cli.tmux_out(&["show-options", "-vt", "=home:", "@tx-view"]),
        "1"
    );
}

#[test]
fn ui_attach_lands_on_the_home_tui_and_the_assistant_comes_up_behind_it() {
    require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    // The outer pane's tty drops a typed line over 1024 bytes, which a full PATH is: type a
    // short script path instead.
    let script = cli.dir.path().join("attach.sh");
    std::fs::write(
        &script,
        format!(
            "export PATH='{}' CLAUDE_CONFIG_DIR='{}'\nexec {}\n",
            cli.fake_claude_path(),
            cli.claude_config_dir().display(),
            attach_command(&cli)
        ),
    )
    .unwrap();
    cli.in_outer_pane(&format!("sh {}", script.display()));
    // `tx update` ran just before and wrote the key fragments as new executable files. The server
    // config runs each one through its interpreter: run directly, the first run of a new file is
    // assessed by macOS one file at a time for the whole machine (370 ms alone, seconds when many
    // run at once), the `home` session only appears after the twelve runs, and the attach would
    // wait for it for 20 to 30 s while the other suites write their own fragments.
    assert!(
        cli.wait_for(15, || cli.tmux_out(&[
            "list-clients",
            "-F",
            "#{client_session}"
        ]) == "home"),
        "no client attached to home"
    );
    assert!(
        cli.wait_for(10, || home_tui_shown(&cli)),
        "the home pane does not show the TUI:\n{}",
        home_pane(&cli)
    );
    // Starting the assistant (a repository, its worktree, the agent) can take over ten seconds
    // while the other suites load the machine; the TUI starts it and the header follows. The
    // fake claude never reports a turn, so the record stays `starting`.
    let assistant_row = || {
        let screen = home_pane(&cli);
        screen.contains("tx-assistant")
            && (screen.contains("assistant ◌ starting") || screen.contains("assistant ● ready"))
    };
    assert!(
        cli.wait_for(30, assistant_row),
        "the header never showed the assistant coming up:\n{}",
        home_pane(&cli)
    );
    let json: serde_json::Value = serde_json::from_str(&cli.ok(&["show", "tx-assistant"])).unwrap();
    assert_ne!(json["state"], "ended");
    assert_eq!(json["tags"], serde_json::json!(["tx-system"]));
    let cwd = std::path::PathBuf::from(json["working_directory"].as_str().unwrap());
    assert!(cwd.starts_with(cli.worktrees_dir()), "{cwd:?}");
    assert!(cwd.ends_with("home--tx-assistant"), "{cwd:?}");
    assert_eq!(json["roles"], serde_json::json!(["COMMON", "TX-ASSISTANT"]));
    assert_eq!(cli.ok(&["ls", "--tag", "tx-system"]).lines().count(), 1);
}

#[test]
fn ui_attach_without_the_roles_installed_shows_the_failed_assistant() {
    require_tmux!();
    let cli = Cli::new();
    let path = cli.fake_claude_path();
    let output = cli.run(
        &["ui", "attach"],
        &[
            ("PATH", &path),
            ("SHELL", SUITE_SHELL),
            ("TMUX", "/tmp/not-the-core.sock,1,0"),
        ],
        "",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("nesting inside another tmux"), "{stderr:?}");
    assert!(cli.tmux(&["has-session", "-t", "=home"]).status.success());
    assert!(
        cli.wait_for(20, || home_pane(&cli).contains("assistant × failed")),
        "the header never reported the failed warm:\n{}",
        home_pane(&cli)
    );
    assert!(home_pane(&cli).contains("COMMON"), "{}", home_pane(&cli));
    assert_eq!(
        cli.run(&["show", "tx-assistant"], &[], "").status.code(),
        Some(1)
    );
    // `r` warms again: the roles are still missing, so it fails again and the home comes back.
    let pid = || cli.tmux_out(&["display-message", "-p", "-t", "=home:", "#{pane_pid}"]);
    let failed_pid = pid();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(
        cli.tmux(&["send-keys", "-t", "=home:", "r"])
            .status
            .success()
    );
    assert!(
        cli.wait_for(20, || pid() != failed_pid
            && home_pane(&cli).contains("assistant × failed")),
        "r did not warm again:\n{}",
        home_pane(&cli)
    );
    // With the roles installed, the next attach's install warms again and the failure clears.
    cli.ok(&["update"]);
    // tmux gives the respawned floor, and the assistant it warms, this command's PATH.
    let installed = cli.run(&["_home-install", "home"], &[("PATH", &path)], "");
    assert!(
        installed.status.success(),
        "{}",
        String::from_utf8_lossy(&installed.stderr)
    );
    assert!(
        cli.wait_for(30, || {
            let screen = home_pane(&cli);
            !screen.contains("failed")
                && (screen.contains("assistant ◌ starting") || screen.contains("assistant ● ready"))
        }),
        "the header never left failed:\n{}",
        home_pane(&cli)
    );
    assert_eq!(cli.ok(&["ls", "--tag", "tx-system"]).lines().count(), 1);
}

#[test]
fn ui_attach_installs_the_floor_on_an_existing_shell_home() {
    require_tmux!();
    let cli = Cli::new();
    cli.write_yaml(&config_disabling("assistant"));
    cli.ok(&["update"]);
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "home", "sh"])
            .status
            .success()
    );
    cli.create("other");
    cli.in_outer_pane(&format!(
        "TMUX= tmux -S {} attach -t =other",
        cli.sock().display()
    ));
    assert!(cli.wait_for(5, || cli.tmux_out(&[
        "list-clients",
        "-F",
        "#{client_session}"
    ]) == "other"));
    let inside = format!("{},1,0", cli.sock().display());
    let output = cli.run(
        &["ui", "attach"],
        &[("SHELL", SUITE_SHELL), ("TMUX", &inside)],
        "",
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        cli.wait_for(5, || home_tui_shown(&cli)),
        "the shell home did not get the floor:\n{}",
        home_pane(&cli)
    );
    let pane = cli.tmux_out(&["display-message", "-p", "-t", "=home:", "#{pane_id}"]);
    assert!(
        cli.tmux_out(&["show-hooks", "-p", "-t", &pane])
            .contains("_home-perform")
    );
}

#[test]
fn ui_attach_with_home_disabled_opens_a_shell() {
    require_tmux!();
    let cli = Cli::new();
    cli.write_yaml("plugins:\n  assistant: { enabled: false }\n  home: { enabled: false }\n");
    cli.create("a");
    cli.in_outer_pane(&attach_command(&cli));
    assert!(
        cli.wait_for(5, || cli.tmux_out(&[
            "list-clients",
            "-F",
            "#{client_session}"
        ]) == "home"),
        "no client attached to home"
    );
    let shell = SUITE_SHELL_NAME;
    assert!(
        cli.wait_for(5, || cli.tmux_out(&[
            "display-message",
            "-p",
            "-t",
            "=home:",
            "#{pane_current_command}"
        ]) == shell),
        "{}",
        cli.tmux_out(&[
            "display-message",
            "-p",
            "-t",
            "=home:",
            "#{pane_current_command}"
        ])
    );
    let pane = cli.tmux_out(&["display-message", "-p", "-t", "=home:", "#{pane_id}"]);
    assert!(
        !cli.tmux_out(&["show-hooks", "-p", "-t", &pane])
            .contains("_home-perform")
    );
}

/// A home whose plugin was disabled after it held the floor: its pane keeps the hook of a verb
/// that is gone and dies with the TUI; the next attach takes the floor apart and gives the pane
/// its shell back.
#[test]
fn ui_attach_with_home_disabled_after_it_was_enabled_repairs_the_pane() {
    require_tmux!();
    let cli = Cli::new();
    cli.write_yaml(&config_disabling("assistant"));
    cli.in_outer_pane(&attach_command(&cli));
    assert!(
        cli.wait_for(10, || home_tui_shown(&cli)),
        "no home TUI:\n{}",
        home_pane(&cli)
    );
    let pane = cli.tmux_out(&["display-message", "-p", "-t", "=home:", "#{pane_id}"]);
    let pane_format = |format: &str| cli.tmux_out(&["display-message", "-p", "-t", &pane, format]);
    cli.write_yaml("plugins:\n  assistant: { enabled: false }\n  home: { enabled: false }\n");
    cli.ok(&["update"]);
    assert!(
        Command::new("kill")
            .arg(pane_format("#{pane_pid}"))
            .status()
            .unwrap()
            .success()
    );
    assert!(
        cli.wait_for(5, || pane_format("#{pane_dead}") == "1"),
        "the TUI did not die"
    );
    let inside = format!("{},1,0", cli.sock().display());
    let output = cli.run(
        &["ui", "attach"],
        &[("SHELL", SUITE_SHELL), ("TMUX", &inside)],
        "",
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let shell = SUITE_SHELL_NAME;
    assert!(
        cli.wait_for(5, || pane_format("#{pane_dead}") == "0"
            && pane_format("#{pane_current_command}") == shell),
        "{} {}",
        pane_format("#{pane_dead}"),
        pane_format("#{pane_current_command}")
    );
    assert!(
        !cli.tmux_out(&["show-hooks", "-p", "-t", &pane])
            .contains("pane-died")
    );
    let option = |name: &str| cli.tmux_out(&["show-options", "-pv", "-t", &pane, name]);
    assert_eq!(option("remain-on-exit"), "off");
    assert_eq!(option("@tx-home-floor"), "");
    assert_eq!(option("remain-on-exit-format"), "");
}

/// `tx _show-session <client> attach-to <session> <pane>` from a terminal attached through an outer
/// tmux: the `tx-attach-to` table takes the terminal's keys under a gold border, a pane number
/// attaches directly (one with no pane, and a stray key, stay in the mode).
#[test]
fn attach_to_a_pane_number_attaches_directly_and_invalid_keys_stay() {
    require_tmux!();
    let cli = Cli::new();
    cli.write_yaml("plugins:\n  assistant: { enabled: false }\n  home: { enabled: false }\n");
    cli.ok(&["update"]);
    for args in [
        &[
            "new-session",
            "-d",
            "-s",
            "host",
            "-x",
            "120",
            "-y",
            "40",
            "sh",
        ][..],
        &["split-window", "-d", "-t", "=host:", "sh"],
        &["new-session", "-d", "-s", "target", "sh"],
    ] {
        assert!(cli.tmux_with_conf(args).status.success(), "{args:?}");
    }
    assert!(
        cli.wait_for(5, || cli
            .tmux_out(&["list-keys", "-T", "tx-attach-to", "Enter"])
            .contains("_attach-to-pane")),
        "tx-attach-to never bound"
    );
    let sock = cli.sock().display().to_string();
    cli.in_outer_pane(&format!("TMUX= tmux -S {sock} attach -t =host"));
    assert!(
        cli.wait_for(10, || cli.tmux_out(&[
            "list-clients",
            "-F",
            "#{client_session}"
        ]) == "host"),
        "the terminal never attached"
    );
    let client = cli.tmux_out(&["list-clients", "-F", "#{client_name}"]);
    let panes = cli.tmux_out(&[
        "list-panes",
        "-t",
        "=host:",
        "-F",
        "#{pane_id} #{pane_index}",
    ]);
    let panes: Vec<(&str, &str)> = panes
        .lines()
        .filter_map(|line| line.split_once(' '))
        .collect();
    let [(first, _), (second, second_index)] = panes[..] else {
        panic!("{panes:?}");
    };
    let table = || {
        cli.tmux_out(&[
            "display-message",
            "-p",
            "-c",
            &client,
            "#{client_key_table}",
        ])
    };
    let border = || {
        cli.tmux_out(&[
            "show-options",
            "-wv",
            "-t",
            "=host:",
            "pane-active-border-style",
        ])
    };
    let press = |key: &str| {
        let sent = Command::new("tmux")
            .arg("-S")
            .arg(cli.outer_sock())
            .args(["-f", "/dev/null", "send-keys", "-t", "=outer:", key])
            .env_remove("TMUX")
            .output()
            .unwrap();
        assert!(sent.status.success(), "{sent:?}");
    };

    cli.ok(&["_show-session", &client, "attach-to", "target", first]);
    assert_eq!(table(), "tx-attach-to");
    let signal = cli.tmux_out(&["show-option", "-gv", "@tx-picking-style"]);
    assert!(!signal.is_empty(), "theme never set @tx-picking-style");
    assert_eq!(border(), signal);

    // A number for a pane that does not exist stays in the picker.
    press("9");
    assert_eq!(
        table(),
        "tx-attach-to",
        "a missing pane number left the mode"
    );

    // A stray key stays in the picker.
    press("x");
    assert_eq!(table(), "tx-attach-to", "a stray key left the mode");

    // A number for an existing pane attaches directly (no Enter needed).
    press(second_index);
    assert!(
        cli.wait_for(10, || cli
            .tmux_out(&["list-clients", "-F", "#{client_session}"])
            .lines()
            .any(|session| session == "target")),
        "the pane number never attached target"
    );
    assert_eq!(
        cli.tmux_out(&[
            "display-message",
            "-p",
            "-t",
            second,
            "#{pane_current_command}"
        ]),
        "tmux"
    );
    assert_eq!(table(), "root");
    assert_eq!(border(), "");
    cli.tmux(&["kill-server"]);
}

#[test]
fn a_moved_key_is_unbound_and_a_null_key_binds_nothing_on_reload() {
    require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    start_server(&cli);
    cli.write_yaml(
        "plugins:\n  picker: { settings: { keys: { open: p } } }\n  \
         kill: { settings: { keys: { kill: null } } }\n  \
         ui: { settings: { keys: { pane_left: M-h, select_pane: C-M-, \
         split_below: null, split_right: v } } }\n",
    );
    let out = cli.ok(&["update"]);
    assert!(out.contains("reloaded"), "{out:?}");
    let bound = |table: &str, key: &str| cli.tmux_out(&["list-keys", "-T", table, key]);
    assert!(cli.wait_for(5, || bound("prefix", "p").contains("pick")));
    assert!(!bound("prefix", "t").contains("pick"));
    assert!(!bound("prefix", "X").contains("kill"));
    assert_eq!(
        cli.tmux_out(&["show-option", "-gv", "@tx-key-kill-kill"]),
        ""
    );
    assert!(bound("prefix", "-").contains("delete-buffer"));
    assert!(bound("prefix", "|").is_empty());
    assert!(bound("prefix", "v").contains("split-window -h"));
    assert!(bound("root", "M-h").contains("tmux-nav"));
    assert!(bound("prefix", "M-h").contains("send-prefix"));
    assert!(!bound("root", "C-h").contains("tmux-nav"));
    assert!(!bound("prefix", "C-h").contains("send-prefix"));
    assert!(bound("root", "C-M-1").contains("select-pane -t 1"));
    assert!(bound("root", "M-1").is_empty());
    let installed = installed(&cli);
    assert!(installed.contains("picker\tkeys=p\t"), "{installed:?}");
    assert!(installed.contains("kill\tkeys=\t"), "{installed:?}");
    let config = cli.ok(&["config"]);
    assert!(config.contains("open: p"), "{config}");
    assert!(config.contains("pane_left: M-h"), "{config}");
    cli.tmux(&["kill-server"]);
}

/// A quote and a backslash are keys tmux binds. No fragment knows of them: each splices its key
/// option between single quotes, and the option's value is written so that this reads as the
/// key (`tx_core::keys::option_word`). Asked of tmux's own parser, in the prefix and the root
/// table, when the server starts and when it reloads; and a reload unbinds them again.
#[test]
fn a_quote_or_a_backslash_is_a_key_that_binds_and_unbinds() {
    require_tmux!();
    let cli = Cli::new();
    cli.write_yaml(
        "plugins:\n  picker: { settings: { keys: { open: \"'\" } } }\n  \
         kill: { settings: { keys: { kill: '\"' } } }\n  \
         edit: { settings: { keys: { edit: \\ } } }\n  \
         timeline: { settings: { keys: { open: \"M-'\" } } }\n  \
         ui: { settings: { keys: { pane_left: \"C-'\", scroll_up: 'C-\\' } } }\n",
    );
    cli.ok(&["update"]);
    assert!(
        cli.tmux_with_conf(&["new-session", "-d", "-s", "probe", "sleep", "60"])
            .status
            .success()
    );
    let bound = |table: &str, key: &str| cli.tmux_out(&["list-keys", "-T", table, key]);
    let all_bound = || {
        bound("prefix", "'").contains("pick")
            && bound("prefix", "\"").contains("kill")
            && bound("prefix", "\\").contains("edit")
            && bound("prefix", "M-'").contains("_timeline-open")
            && bound("root", "C-'").contains("tmux-nav")
            && bound("prefix", "C-'").contains("send-prefix")
            && bound("root", "C-\\").contains("PageUp")
    };
    assert!(cli.wait_for(5, all_bound), "on start");
    assert_eq!(
        cli.tmux_out(&["show-option", "-gv", "@tx-key-kill-kill"]),
        "\""
    );
    let installed = installed(&cli);
    assert!(installed.contains("picker\tkeys='\t"), "{installed:?}");
    assert!(installed.contains("edit\tkeys=\\\t"), "{installed:?}");
    let out = cli.ok(&["update"]);
    assert!(out.contains("reloaded"), "{out:?}");
    assert!(all_bound(), "after a reload");
    cli.write_yaml("");
    let out = cli.ok(&["update"]);
    assert!(out.contains("reloaded"), "{out:?}");
    assert!(cli.wait_for(5, || bound("prefix", "t").contains("pick")));
    // A key tx leaves is unbound again, or holds tmux's own binding where tmux has one
    // (prefix+' and prefix+" do).
    for (table, key, tx_command) in [
        ("prefix", "'", "pick"),
        ("prefix", "\"", "kill"),
        ("prefix", "\\", "edit"),
        ("prefix", "M-'", "_timeline-open"),
        ("root", "C-'", "tmux-nav"),
        ("prefix", "C-'", "send-prefix"),
        ("root", "C-\\", "PageUp"),
    ] {
        let binding = bound(table, key);
        assert!(!binding.contains(tx_command), "{table} {key}: {binding}");
    }
    assert!(bound("prefix", "\"").contains("split-window"));
    cli.tmux(&["kill-server"]);
}

#[test]
fn a_key_setting_tx_cannot_bind_puts_that_plugin_in_error_naming_the_key() {
    let cli = Cli::new();
    for (yaml, plugin, names) in [
        (
            "plugins:\n  picker: { settings: { keys: { open: two words } } }\n",
            "picker",
            "keys.open",
        ),
        (
            "plugins:\n  picker: { settings: { keys: { opne: p } } }\n",
            "picker",
            "keys.opne",
        ),
        (
            "plugins:\n  ui: { settings: { keys: { select_pane: M-1 } } }\n",
            "ui",
            "keys.select_pane",
        ),
    ] {
        cli.write_yaml(yaml);
        // One plugin's mistake: every other verb still runs.
        cli.ok(&["ls"]);
        let plugins = cli.ok(&["plugins"]);
        let line = plugins
            .lines()
            .find(|line| line.starts_with(&format!("{plugin}\t")))
            .unwrap_or_default();
        assert!(
            line.contains("\terror") && line.contains(names),
            "{yaml}: {plugins}"
        );
        let others = plugins
            .lines()
            .filter(|line| !line.starts_with(&format!("{plugin}\t")));
        assert!(
            others.clone().all(|line| !line.contains("\terror")),
            "{plugins}"
        );
    }
}

/// Settings the ui plugin cannot take put it in error, and an update publishes only what the
/// active plugins list: it would prune the ui's files from under a running server. So the update
/// stops first, naming the plugin, the file and the setting, and what is installed stays.
#[test]
fn update_stops_on_refused_settings_and_leaves_what_is_installed() {
    let cli = Cli::new();
    cli.ok(&["update"]);
    let installed_files = [
        "keys/ui.tmux",
        "bin/tmux-nav",
        "conf/tmux.conf",
        "nvim/plugin/tx.lua",
    ];
    let conf = std::fs::read_to_string(cli.conf()).unwrap();
    let record = installed(&cli);
    cli.write_yaml("plugins:\n  ui: { settings: { keys: { pane_lft: M-h } } }\n");
    let output = cli.run(&["update"], &[], "");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "tx: update: {}: plugins.ui.settings.keys.pane_lft: no such action",
            cli.state().join("config.yaml").display()
        )),
        "{stderr}"
    );
    assert!(stderr.contains("run tx update again"), "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("ui: "), "no updater ran: {stdout}");
    for file in installed_files {
        assert!(cli.state().join(file).is_file(), "{file} is gone");
    }
    assert_eq!(std::fs::read_to_string(cli.conf()).unwrap(), conf);
    assert_eq!(installed(&cli), record);
    // Only the update stops: every other verb runs with the one plugin in error.
    cli.ok(&["ls"]);
    // With the file fixed the update goes through.
    cli.write_yaml("plugins:\n  ui: { settings: { keys: { pane_left: M-h } } }\n");
    let out = cli.ok(&["update"]);
    assert!(
        out.contains(&format!("ui: {}", cli.conf().display())),
        "{out}"
    );
}

/// A sandbox whose config directory is a directory of its own, `<dir>/config`: the flag that
/// says so, and the directory.
fn own_config(cli: &Cli) -> (String, PathBuf) {
    let config = cli.dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    (config.to_str().unwrap().to_owned(), config)
}

#[test]
fn the_users_tmux_conf_is_sourced_last_and_wins() {
    require_tmux!();
    let cli = Cli::new();
    let (config_flag, config) = own_config(&cli);
    let update = || cli.ok(&["--config-dir", &config_flag, "update"]);
    update();
    let conf = std::fs::read_to_string(cli.conf()).unwrap();
    assert!(
        conf.ends_with(&format!(
            "keys/usage.tmux\"\nsource-file -q \"{}/tmux.conf\"\n",
            config.display()
        )),
        "{conf}"
    );
    // A missing file is silent.
    start_server(&cli);
    assert_eq!(cli.tmux_out(&["show-option", "-gv", "prefix"]), "C-a");
    cli.tmux(&["kill-server"]);

    std::fs::write(
        config.join("tmux.conf"),
        "set -g prefix C-s\nbind t display-message mine\nbind | display-message custom-split\n",
    )
    .unwrap();
    assert!(
        cli.tmux_with_conf(&["new-session", "-d", "-s", "probe", "sleep", "60"])
            .status
            .success()
    );
    let mine = || {
        cli.tmux_out(&["show-option", "-gv", "prefix"]) == "C-s"
            && cli
                .tmux_out(&["list-keys", "-T", "prefix", "t"])
                .contains("mine")
            && cli
                .tmux_out(&["list-keys", "-T", "prefix", "|"])
                .contains("custom-split")
    };
    assert!(cli.wait_for(5, mine), "the user's file lost on start");
    assert!(update().contains("reloaded"));
    assert!(mine(), "the user's file lost on reload");
    cli.tmux(&["kill-server"]);
}

/// Two actions on one key: the later fragment would take it from the earlier one without a
/// word, so the updater refuses, naming both settings, before it writes anything.
#[test]
fn one_key_for_two_actions_is_refused_naming_both_settings() {
    let cli = Cli::new();
    cli.write_yaml("plugins:\n  home: { settings: { keys: { open: n } } }\n");
    let stderr = cli.fails(&["update"], 1);
    assert!(stderr.contains("prefix+n is set for both"), "{stderr}");
    assert!(
        stderr.contains("plugins.spawn.settings.keys.new_agent")
            && stderr.contains("plugins.home.settings.keys.open"),
        "{stderr}"
    );
    assert!(
        !cli.state().join("keys/.installed").exists(),
        "nothing recorded"
    );
    let conf = std::fs::read_to_string(cli.conf()).unwrap_or_default();
    assert!(!conf.contains("@tx-bin"), "nothing composed: {conf:?}");
    // tmux reads `c-t` as `C-t`: another spelling of a taken key collides too.
    cli.write_yaml(
        "plugins:\n  picker: { settings: { keys: { open: C-t } } }\n  \
         home: { settings: { keys: { open: c-t } } }\n",
    );
    assert!(cli.fails(&["update"], 1).contains("is set for both"));
    cli.write_yaml("plugins:\n  picker: { settings: { keys: { open: C-a } } }\n");
    let stderr = cli.fails(&["update"], 1);
    assert!(stderr.contains("prefix+C-a is set for both"), "{stderr}");
    assert!(
        stderr.contains("plugins.ui.settings.keys.send_prefix"),
        "{stderr}"
    );
    // The root table and the prefix table are separate: only the same table collides.
    cli.write_yaml("plugins:\n  ui: { settings: { keys: { scroll_up: C-d } } }\n");
    let stderr = cli.fails(&["update"], 1);
    assert!(stderr.contains("C-d is set for both"), "{stderr}");
    assert!(!stderr.contains("prefix+C-d"), "{stderr}");
}

/// A key that ends in `-` is one key, not a family of nine: it is recorded as itself, so a
/// reload can unbind it once it moves, and it collides as itself.
#[test]
fn a_key_ending_in_a_dash_is_recorded_and_collides_as_one_key() {
    let cli = Cli::new();
    cli.write_yaml(
        "plugins:\n  picker: { settings: { keys: { open: \"-\" } } }\n  \
         ui: { settings: { keys: { scroll_up: C--, split_below: null } } }\n",
    );
    cli.ok(&["update"]);
    let installed = installed(&cli);
    assert!(installed.contains("picker\tkeys=-\t"), "{installed:?}");
    let ui = installed
        .lines()
        .find(|line| line.starts_with("ui\t"))
        .unwrap();
    assert!(
        ui.contains(" C-- ") && !ui.contains("C--1") && ui.contains("M-1 "),
        "{ui:?}"
    );
    cli.write_yaml("plugins:\n  picker: { settings: { keys: { open: \"-\" } } }\n");
    let stderr = cli.fails(&["update"], 1);
    assert!(stderr.contains("prefix+- is set for both"), "{stderr}");
    assert!(
        stderr.contains("plugins.ui.settings.keys.split_below"),
        "{stderr}"
    );
}

/// An error in the user's own tmux.conf is reported as tmux words it, file and line, and the
/// record of what is bound is written all the same: tx's own part of the reload was applied.
#[test]
fn an_error_in_the_users_tmux_conf_is_reported_with_its_file_and_line() {
    require_tmux!();
    let cli = Cli::new();
    let (config_flag, config) = own_config(&cli);
    cli.ok(&["--config-dir", &config_flag, "update"]);
    start_server(&cli);
    std::fs::write(config.join("tmux.conf"), "set -g @mine yes\nbind-key\n").unwrap();
    std::fs::write(
        config.join("config.yaml"),
        "plugins:\n  picker: { settings: { keys: { open: p } } }\n",
    )
    .unwrap();
    let stderr = cli.fails(&["--config-dir", &config_flag, "update"], 1);
    assert!(
        stderr.contains(&format!("{}/tmux.conf:2:", config.display())),
        "{stderr}"
    );
    assert!(installed(&cli).contains("picker\tkeys=p\t"), "{stderr}");
    assert!(
        cli.tmux_out(&["list-keys", "-T", "prefix", "p"])
            .contains("pick")
    );
    cli.tmux(&["kill-server"]);
}

/// One directory as both config and data: the user's tmux.conf is where tx writes its own, and
/// their nvim/tx.lua where it prunes. The update refuses, before it publishes anything, instead
/// of destroying either.
#[test]
fn a_users_file_in_a_directory_that_is_also_data_is_not_destroyed() {
    let cli = Cli::new();
    std::fs::create_dir_all(cli.state().join("nvim")).unwrap();
    for (file, text) in [
        ("tmux.conf", "# MY OWN\n"),
        ("nvim/tx.lua", "vim.g.mine = 1\n"),
    ] {
        let path = cli.state().join(file);
        std::fs::write(&path, text).unwrap();
        let stderr = cli.fails(&["update"], 1);
        assert!(
            stderr.contains(&format!("{} is your own file", path.display())),
            "{stderr}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert!(!cli.state().join("keys").exists(), "nothing published");
        std::fs::remove_file(&path).unwrap();
    }
    // The file tx generated itself is not the user's: a second update overwrites it.
    cli.ok(&["update"]);
    cli.ok(&["update"]);
}

/// A record from before root keys were recorded cannot say which root keys to unbind: the
/// update says to restart the server.
#[test]
fn a_record_without_root_keys_gets_the_restart_hint() {
    require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    start_server(&cli);
    let path = cli.state().join("keys/.installed");
    let old: String = installed(&cli)
        .lines()
        .map(|line| {
            line.split('\t')
                .filter(|field| !field.starts_with("root="))
                .collect::<Vec<_>>()
                .join("\t")
                + "\n"
        })
        .collect();
    std::fs::write(&path, old).unwrap();
    let out = cli.ok(&["update"]);
    assert_eq!(
        out,
        updated(&[
            &cli.conf().display().to_string(),
            "reloaded",
            "legacy bindings may remain; restart the server to drop them",
        ])
    );
    assert!(installed(&cli).contains("\troot="));
    assert!(!cli.ok(&["update"]).contains("legacy"));
    cli.tmux(&["kill-server"]);
}

/// The update restores tmux's binding on a running server and leaves nothing beside the socket.
#[test]
fn a_key_an_action_leaves_gets_the_binding_of_tmux_back_without_a_restart() {
    require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    start_server(&cli);
    let bound = |key: &str| cli.tmux_out(&["list-keys", "-T", "prefix", key]);
    assert!(bound("c").ends_with(" new-window"), "tmux's own");

    cli.write_yaml("plugins:\n  spawn: { settings: { keys: { new_agent: N } } }\n");
    let out = cli.ok(&["update"]);
    assert_eq!(
        out,
        updated(&[&cli.conf().display().to_string(), "reloaded"])
    );
    assert!(cli.wait_for(5, || bound("N").contains("tmux-new-agent")));
    assert!(bound("n").ends_with(" next-window"), "{:?}", bound("n"));

    // Onto one of tmux's keys and off it again: both get tmux's binding back.
    cli.write_yaml("plugins:\n  spawn: { settings: { keys: { new_agent: c } } }\n");
    cli.ok(&["update"]);
    assert!(cli.wait_for(5, || bound("c").contains("tmux-new-agent")));
    assert!(bound("N").is_empty(), "tmux binds nothing there");
    cli.write_yaml("");
    cli.ok(&["update"]);
    assert!(cli.wait_for(5, || bound("n").contains("tmux-new-agent")));
    assert!(bound("c").ends_with(" new-window"), "{:?}", bound("c"));

    // A key set to null, and one whose binding tmux writes with braces and quotes.
    cli.write_yaml("plugins:\n  assistant: { settings: { keys: { ask: null } } }\n");
    cli.ok(&["update"]);
    assert!(
        bound("/").contains("command-prompt") && bound("/").contains("list-keys -1N"),
        "{:?}",
        bound("/")
    );
    for left in ["stock.sock", "stock.tmux"] {
        assert!(!cli.sock().with_file_name(left).exists(), "{left}");
    }
    cli.tmux(&["kill-server"]);
}

/// A retired IDE leaves the prefix table of a running server as tmux ships it.
#[test]
fn retiring_the_ide_gives_the_prefix_table_back_to_tmux() {
    require_tmux!();
    let cli = Cli::new();
    cli.ok(&["update"]);
    start_server(&cli);
    let stock_socket = cli.state().join("stock-of-the-test.sock");
    let stock = Command::new("tmux")
        .args(["-f", "/dev/null", "-S"])
        .arg(&stock_socket)
        .args(["start-server", ";", "list-keys", "-T", "prefix"])
        .env_remove("TMUX")
        .output()
        .unwrap();
    assert!(stock.status.success());
    cli.write_yaml(&config_disabling("ui"));
    cli.ok(&["update"]);
    assert_eq!(cli.tmux_out(&["show-option", "-gv", "prefix"]), "C-b");
    assert_eq!(
        cli.tmux_out(&["list-keys", "-T", "prefix"]),
        String::from_utf8(stock.stdout).unwrap().trim()
    );
    cli.tmux(&["kill-server"]);
}
