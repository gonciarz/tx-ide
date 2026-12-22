//! Shipped-plugin CLI smoke tests across the full workspace bundle set: registered engines,
//! default active plugins, plugin verbs in help, view-attributed `tx send`, and `harness check`.

use std::path::Path;
use std::time::{Duration, Instant};

use tx_tests::{Cli, cwd_of, lists_verb};

fn rows(listing: &str) -> Vec<&str> {
    listing.lines().collect()
}

fn position(rows: &[&str], row: &str) -> usize {
    rows.iter()
        .position(|candidate| *candidate == row)
        .unwrap_or_else(|| panic!("{row:?} missing from {rows:?}"))
}

fn json_row(cli: &Cli, id: &str) -> serde_json::Value {
    let rows: serde_json::Value = serde_json::from_str(&cli.ok(&["plugins", "--json"])).unwrap();
    let mut found = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["id"] == id)
        .cloned();
    let row = found
        .next()
        .unwrap_or_else(|| panic!("no row for {id}: {rows}"));
    assert!(found.next().is_none(), "two rows for {id}: {rows}");
    row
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
fn engines_are_registered() {
    let cli = Cli::shipped();
    assert_eq!(
        cli.ok_with_engine_clis(&["engines"]),
        "antigravity\nclaude\ncodex\ncursor\nneywa\n"
    );
    assert!(cli.state().join("tmux.conf").is_file());
}

#[test]
fn send_from_view_attributes_the_view_name() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    let repository = cli.repository("w");
    let path = cli.shim_path(&[("claude", "exec cat > input.txt")]);
    let output = cli.run(
        &[
            "create",
            "ag-1",
            "--cwd",
            repository.to_str().unwrap(),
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
    let cwd = cwd_of(&cli, "ag-1");

    cli.ok(&[
        "process", "open", "notes", "--kind", "shell", "--", "sleep", "600",
    ]);
    let fake_tmux = format!("{},0,0", cli.sock().display());
    let view_pane = cli.tmux_out(&["display-message", "-p", "-t", "=notes:", "#{pane_id}"]);
    let output = cli.run(
        &["send", "--via", "ignored", "ag-1", "from notes"],
        &[("TMUX", &fake_tmux), ("TMUX_PANE", &view_pane)],
        "",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // An id core does not know is no agent: the view still names the sender.
    let output = cli.run(
        &["send", "ag-1", "unknown id"],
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
    let deadline = Instant::now() + Duration::from_secs(5);
    let typed = loop {
        let text = wait_for_file(&cwd.join("input.txt"), Duration::from_secs(5));
        if text.lines().count() >= 2 || Instant::now() >= deadline {
            break text;
        }
    };
    assert_eq!(
        typed,
        "<from-user session=\"notes\">from notes</from-user>\n<from-user session=\"notes\">unknown id</from-user>\n"
    );
}

#[test]
fn without_a_yaml_every_plugin_is_active() {
    let cli = Cli::shipped();
    let listing = cli.ok(&["plugins"]);
    let rows = rows(&listing);
    for row in [
        "engine-claude\tactive",
        "engine-codex\tactive",
        "ui\tactive",
        "labels\tactive",
        "kill\tactive",
        "picker\tactive",
        "edit\tactive",
    ] {
        position(&rows, row);
    }
    assert!(
        !rows.iter().any(|row| row.starts_with("views\t")),
        "{rows:?}"
    );
    assert_eq!(
        cli.ok_with_engine_clis(&["engines"]),
        "antigravity\nclaude\ncodex\ncursor\nneywa\n"
    );
}

#[test]
fn a_disabled_engine_disappears() {
    let cli = Cli::shipped();
    cli.write_yaml("plugins:\n  engine-codex: { enabled: false }\n");
    let listing = cli.ok(&["plugins"]);
    let rows = rows(&listing);
    position(&rows, "engine-codex\tdisabled");
    position(&rows, "engine-claude\tactive");
    position(&rows, "kill\tactive");
    assert_eq!(
        cli.ok_with_engine_clis(&["engines"]),
        "antigravity\nclaude\ncursor\nneywa\n"
    );
}

#[test]
fn help_lists_plugin_verbs() {
    let cli = Cli::shipped();
    let help = cli.ok(&["help"]);
    for verb in ["pick", "_edit-tag", "kill", "whoami", "ui"] {
        assert!(lists_verb(&help, verb), "{verb} missing from help:\n{help}");
    }
}

#[test]
fn disabled_ui_hides_verbs() {
    let cli = Cli::shipped();
    cli.write_yaml("plugins:\n  ui: { enabled: false }\n");
    cli.fails(&["ui", "attach"], 2);
    let listing = cli.ok(&["plugins"]);
    let rows = rows(&listing);
    position(&rows, "ui\tdisabled");
    position(&rows, "kill\tactive");
}

#[test]
fn an_entry_that_names_no_plugin_keeps_shipped_verbs_working() {
    let cli = Cli::shipped();
    cli.write_yaml(
        "plugins:\n  pikcer: { enabled: false }\n  engine-cloud: {}\n  \
         hooks:\n    settings: { stuck_after_seconds: 600 }\n  kill: { enabled: false }\n",
    );
    let listing = cli.ok(&["plugins"]);
    let rows = rows(&listing);
    assert_eq!(
        rows[rows.len() - 3..],
        ["engine-cloud\tmissing", "hooks\tmissing", "pikcer\tmissing"],
        "{rows:?}"
    );
    position(&rows, "kill\tdisabled");
    position(&rows, "picker\tactive");
    assert_eq!(
        json_row(&cli, "pikcer"),
        serde_json::json!({
            "id": "pikcer", "status": "missing", "detail": null, "origin": null,
            "directory": null, "description": null, "tier": null, "requires": [], "needs": [],
            "verbs": [], "engine": null,
        })
    );
    assert_eq!(
        cli.ok_with_engine_clis(&["engines"]),
        "antigravity\nclaude\ncodex\ncursor\nneywa\n"
    );
    assert!(cli.ok(&["help"]).contains("plugin verbs:"));
    cli.ok(&["ls"]);
    cli.ok(&["layout", "ls"]);
}

#[test]
fn shipped_plugins_pass_harness_check() {
    let cli = Cli::shipped();
    let shipped_dir = cli.state().join("shipped");
    std::fs::create_dir_all(&shipped_dir).unwrap();
    std::fs::write(
        shipped_dir.join(".stamp"),
        format!(
            r#"{{"tx_version": "{}", "api": 1, "bundles": "/b", "binaries": "/c", "linked": false}}"#,
            env!("CARGO_PKG_VERSION")
        ),
    )
    .unwrap();
    let rows: serde_json::Value = serde_json::from_str(&cli.ok(&["plugins", "--json"])).unwrap();
    let plugins = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| !matches!(row["status"].as_str().unwrap(), "error" | "missing"))
        .count();
    let output = cli.run(&["harness", "check", "--plugins"], &[], "");
    let shipped = format!("{}/", tx_tests::shipped().display());
    let out: String = String::from_utf8(output.stdout)
        .unwrap()
        .split_inclusive('\n')
        .filter(|line| {
            !(line.starts_with(&shipped) && line.contains("/plugin.yaml: warning: needs "))
        })
        .collect();
    assert_eq!(
        (output.status.code(), out),
        (Some(0), format!("ok: {plugins} plugins\n"))
    );
}
