//! The picker plugin through the binary: the feed, the nesting `pick`, the plugin switch.

use std::process::Command;

use tx_tests::{Cli, pane_id_of};

fn assert_rows(feed: &str, expected: usize) {
    let lines: Vec<&str> = feed.lines().collect();
    assert_eq!(lines.len(), expected, "{feed:?}");
    for line in lines {
        let fields: Vec<&str> = line.split('\t').collect();
        assert_eq!(fields.len(), 5, "{line:?}");
        assert!(fields[3].starts_with('$'), "{line:?}");
    }
}

#[test]
fn list_prints_one_row_per_running_session() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["picker"]);
    cli.create_fake("a");
    cli.create_fake("b");
    assert_rows(&cli.ok(&["_list"]), 2);
}

#[test]
fn list_tolerates_malformed_hooks_ext() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["picker"]);
    let id = cli.create_fake("a");
    cli.create_fake("b");
    let record = tx_tests::record_path(&cli, &id);
    let mut json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
    json["ext"] = serde_json::json!({"hooks": 5});
    std::fs::write(&record, json.to_string()).unwrap();
    assert_rows(&cli.ok(&["_list"]), 2);
}

#[test]
fn list_is_empty_newline_without_sessions() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["picker"]);
    assert_eq!(cli.ok(&["_list"]), "\n");
}

#[test]
fn pick_nests_into_a_view_pane() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("fzf not available; skipping");
        return;
    }
    let cli = Cli::with_plugins_and_fake_engine(&["picker"]);
    let shell = if Command::new("zsh").arg("-c").arg(":").output().is_ok() {
        "zsh"
    } else {
        "sh"
    };
    cli.create_fake("inner");
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "Views", "-c", "/tmp", shell])
            .status
            .success()
    );
    // A home base, as `tx ui attach` marks it: its shell pane hosts nested attaches.
    for (option, value) in [("@tx-view", "1"), ("@tx-view-kind", "home")] {
        let set = cli.tmux(&["set-option", "-t", "=Views:", option, value]);
        assert!(
            set.status.success(),
            "{}",
            String::from_utf8_lossy(&set.stderr)
        );
    }
    let pane = pane_id_of(&cli, "Views");
    // `run-shell` stands in for the prefix+t popup: like the popup it runs `pick` with `$TMUX`
    // set while the pane's foreground process is still the shell.
    let pick = format!(
        "FZF_DEFAULT_OPTS='--filter=inner' {} {} pick",
        tx_tests::tx_bin().display(),
        cli.arguments()
    );
    assert!(
        cli.tmux(&["run-shell", "-b", "-t", &pane, &pick])
            .status
            .success()
    );
    let mut clients = String::new();
    let mut pane_tty = String::new();
    let nested = cli.wait_for(5, || {
        pane_tty = cli.tmux_out(&["display-message", "-p", "-t", &pane, "#{pane_tty}"]);
        clients = cli.tmux_out(&["list-clients", "-F", "#{client_tty} #{session_name}"]);
        let expected = format!("{pane_tty} inner");
        clients.lines().any(|line| line == expected)
    });
    assert!(
        nested,
        "pane never hosted the nested session (pane_tty={pane_tty:?}): {clients:?}"
    );
}

fn plugin_row(cli: &Cli, id: &str) -> serde_json::Value {
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(&cli.ok(&["plugins", "--json"])).unwrap();
    rows.into_iter().find(|row| row["id"] == id).unwrap()
}

#[test]
fn picker_is_listed_active() {
    let cli = Cli::with_plugins(&["picker"]);
    assert_eq!(plugin_row(&cli, "picker")["origin"], "shipped");
    assert!(
        cli.ok(&["plugins"])
            .lines()
            .any(|line| line == "picker\tactive"),
        "{}",
        cli.ok(&["plugins"])
    );
}

#[test]
fn disabled_picker_hides_its_verbs() {
    let cli = Cli::with_plugins(&["picker"]);
    cli.write_yaml("plugins:\n  picker: { enabled: false }\n");
    cli.fails(&["pick"], 2);
    cli.fails(&["_list"], 2);
    assert!(
        cli.ok(&["plugins"])
            .lines()
            .any(|line| line == "picker\tdisabled"),
        "{}",
        cli.ok(&["plugins"])
    );
}
