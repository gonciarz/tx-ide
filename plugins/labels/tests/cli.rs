//! The labels plugin through the binary: the pane-border and tree-label feeds, and `whoami`.

use std::process::Command;

use tx_tests::{Cli, lists_verb, pane_id_of};

#[test]
fn pane_info_two_lines() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["labels"]);
    let id = cli.create_fake("a");
    cli.ok(&["tag", "a", "x", "y"]);
    assert_eq!(cli.ok(&["_pane-info", &id]), "a\nx,y\n");
}

#[test]
fn pane_info_unknown_is_two_empty_lines() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["labels"]);
    assert_eq!(cli.ok(&["_pane-info", "nope"]), "\n\n");
}

#[test]
fn tmux_name_prints_dollar_target_for_live_only() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["labels"]);
    cli.create_fake("a");
    cli.create_fake("b");
    let target = cli.ok(&["_tmux-name", "a"]);
    assert!(
        target.starts_with('$') && target.ends_with('\n') && target.trim().len() > 1,
        "{target:?}"
    );
    assert_eq!(
        target.trim(),
        cli.tmux_out(&["display-message", "-p", "-t", "=a:", "#{session_id}"])
    );
    cli.ok(&["stop", "b"]);
    assert_eq!(cli.ok(&["_tmux-name", "b"]), "");
    assert_eq!(cli.ok(&["_tmux-name", "nope"]), "");
}

#[test]
fn relabel_sets_tx_name_with_chips() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["labels"]);
    cli.create_fake("n");
    cli.create_fake("plain");
    cli.ok(&["tag", "n", "a", "b"]);
    assert_eq!(cli.ok(&["_relabel"]), "");
    assert_eq!(
        cli.tmux_out(&["show-options", "-vqt", "=n:", "@tx-name"]),
        "n [a,b]"
    );
    assert_eq!(
        cli.tmux_out(&["show-options", "-vqt", "=plain:", "@tx-name"]),
        "plain"
    );
}

#[test]
fn pane_label_dash_when_nothing_nested() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["labels"]);
    cli.create_fake("a");
    let pane = pane_id_of(&cli, "a");
    assert_eq!(
        cli.ok(&["_pane-label", &pane, "0"]),
        "#[fg=default,dim]\u{2014}#[default]"
    );
}

#[test]
fn pane_label_shows_nested_session() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["labels"]);
    cli.create_fake("inner");
    cli.ok(&["tag", "inner", "t1"]);
    // An interactive shell that reads none of the operator's rc files.
    let shell = if Command::new("zsh").arg("-c").arg(":").output().is_ok() {
        "zsh -f"
    } else {
        "sh"
    };
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "outer", "-c", "/tmp", shell])
            .status
            .success()
    );
    let pane = pane_id_of(&cli, "outer");
    let attach = format!(
        "TMUX= tmux -S {} attach -t '=inner'",
        cli.sock().to_str().unwrap()
    );
    assert!(
        cli.tmux(&["send-keys", "-t", "=outer:", &attach, "Enter"])
            .status
            .success()
    );
    // A shell typing into a fresh pane can take seconds under load.
    assert!(
        cli.wait_for(15, || !cli.tmux_out(&["list-clients"]).is_empty()),
        "nested client never attached"
    );
    let label = cli.ok(&["_pane-label", &pane]);
    assert!(
        label.contains("#[#{?pane_active,bold,nobold}]inner#[default]"),
        "{label:?}"
    );
    assert!(label.contains("]t1#[default]"), "{label:?}");
    assert!(!label.ends_with('\n'), "{label:?}");
    let _ = cli.tmux(&["kill-session", "-t", "=outer"]);
}

#[test]
fn whoami_outside_server_exits_1() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["labels"]);
    let output = cli.run(&["whoami"], &[], "");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "tx whoami: not inside the tx tmux server\n"
    );
}

#[test]
fn labels_is_listed_active() {
    let cli = Cli::with_plugins(&["labels"]);
    assert!(
        cli.ok(&["plugins"])
            .lines()
            .any(|line| line == "labels\tactive"),
        "{}",
        cli.ok(&["plugins"])
    );
}

#[test]
fn disabled_labels_hides_its_verbs() {
    let cli = Cli::with_plugins(&["labels"]);
    cli.write_yaml("plugins:\n  labels: { enabled: false }\n");
    for verb in [
        "whoami",
        "_pane-info",
        "_tmux-name",
        "_relabel",
        "_pane-label",
    ] {
        cli.fails(&[verb], 2);
    }
    let help = cli.ok(&["help"]);
    assert!(lists_verb(&help, "create"), "{help}");
}

fn plugin_row(cli: &Cli, id: &str) -> serde_json::Value {
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(&cli.ok(&["plugins", "--json"])).unwrap();
    rows.into_iter().find(|row| row["id"] == id).unwrap()
}

/// The border label runs the program the plugin is: `tx-labels` as a bundle, so tmux starts it
/// directly.
#[test]
fn the_label_program_is_the_bundles_program() {
    let cli = Cli::with_plugins(&["labels"]);
    assert_eq!(plugin_row(&cli, "labels")["origin"], "shipped");
    let program = cli.ok(&["_label-program"]);
    assert!(program.ends_with("/tx-labels\n"), "{program:?}");
}
