//! Processes and views through the binary, the guard on an agent's session,
//! orphans closed on listing, and prefix+X on a view.

mod common_cli;

use std::process::Command;

use common_cli::{Cli, pane_id_of, state_of};

fn session_option(cli: &Cli, session: &str, option: &str) -> String {
    cli.tmux_out(&["show-options", "-vqt", &format!("={session}:"), option])
}

fn has_session(cli: &Cli, name: &str) -> bool {
    cli.tmux(&["has-session", "-t", &format!("={name}")])
        .status
        .success()
}

#[test]
fn process_open_ls_and_close() {
    require_tmux!();
    let cli = Cli::new();
    let id = cli.create("a");
    let cwd = cli.dir.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    assert_eq!(
        cli.ok(&[
            "process",
            "open",
            "qa-shell",
            "--kind",
            "shell",
            "--parent",
            "a",
            "--cwd",
            cwd.to_str().unwrap(),
            "--tag",
            "qa",
            "--tag",
            "x",
            "--bound",
            "b1",
            "--",
            "sleep",
            "600",
        ]),
        "qa-shell\n"
    );
    assert_eq!(session_option(&cli, "qa-shell", "@tx-view"), "1");
    assert_eq!(session_option(&cli, "qa-shell", "@tx-view-kind"), "shell");
    assert_eq!(session_option(&cli, "qa-shell", "@tx-view-parent"), id);
    assert_eq!(session_option(&cli, "qa-shell", "@tx-view-bound"), "b1");
    assert_eq!(session_option(&cli, "qa-shell", "@tx-view-tags"), "qa,x");
    assert!(!session_option(&cli, "qa-shell", "@tx-view-created").is_empty());
    assert_eq!(
        cli.tmux_out(&[
            "display-message",
            "-p",
            "-t",
            "=qa-shell:",
            "#{pane_start_command}"
        ]),
        "sleep 600"
    );
    // The shell has no agent record. It appears in `tx process ls` with its parent's
    // name.
    assert!(!cli.ok(&["ls"]).contains("qa-shell"));
    let listed = cli.ok(&["process", "ls"]);
    assert!(listed.lines().any(|line| line.starts_with("a\tllm\t")));
    assert!(listed.contains(&format!(
        "qa-shell\tshell\ta\t{}\tqa,x\tb1\n",
        cwd.display()
    )));
    assert!(cli.ok(&["ui", "view", "ls"]).is_empty());
    assert!(
        cli.fails(&["ui", "view", "close", "qa-shell"], 1)
            .contains("tx process close")
    );
    assert!(has_session(&cli, "qa-shell"));
    assert_eq!(cli.ok(&["process", "close", "qa-shell"]), "");
    assert!(!has_session(&cli, "qa-shell"));
    let output = cli.run(&["process", "close", "qa-shell"], &[], "");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "tx: no session named 'qa-shell'\n"
    );
    assert_ne!(state_of(&cli, "a"), "ended");
}

#[test]
fn process_open_uses_the_default_shell_and_current_directory_without_ui() {
    require_tmux!();
    let cli = Cli::new();
    cli.write_yaml("plugins:\n  ui: { enabled: false }\n");
    cli.fails(&["view", "ls"], 2);
    cli.fails(&["ui", "view", "ls"], 2);
    let cwd = cli.dir.path().join("here");
    std::fs::create_dir_all(&cwd).unwrap();
    let output = cli
        .command(
            &["process", "open", "plain", "--kind", "editor"],
            &[("SHELL", "sh")],
        )
        .current_dir(&cwd)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        cli.tmux_out(&[
            "display-message",
            "-p",
            "-t",
            "=plain:",
            "#{pane_start_command}"
        ]),
        "sh"
    );
    assert_eq!(
        cli.tmux_out(&["display-message", "-p", "-t", "=plain:", "#{session_path}"]),
        cwd.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(cli.ok(&["process", "ls"]).split('\t').nth(2), Some(""));
    cli.ok(&["process", "close", "plain"]);
    assert!(!has_session(&cli, "plain"));
}

#[test]
fn process_open_rejects_a_taken_name_a_missing_kind_and_an_unknown_parent() {
    require_tmux!();
    let cli = Cli::new();
    cli.create("a");
    cli.ok(&[
        "process", "open", "s", "--kind", "shell", "--", "sleep", "600",
    ]);
    let taken = cli.run(
        &[
            "process", "open", "s", "--kind", "shell", "--", "sleep", "600",
        ],
        &[],
        "",
    );
    assert_eq!(taken.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&taken.stderr).contains("a session named 's' already exists"),
        "{taken:?}"
    );
    let usage = cli.fails(&["process", "open", "t"], 2);
    assert!(usage.contains("tx process —"), "{usage}");
    cli.fails(&["ui", "view", "nope"], 2);
    cli.fails(&["ui", "process", "ls"], 2);
    for kind in ["home", "layout", "tutor"] {
        cli.fails(&["process", "open", "t", "--kind", kind], 2);
    }
    let parent = cli.run(
        &[
            "process", "open", "t", "--kind", "shell", "--parent", "ghost",
        ],
        &[],
        "",
    );
    assert_eq!(parent.status.code(), Some(1));
    assert!(!has_session(&cli, "t"));
}

/// `tx ui view close` on an agent's tmux session is refused: the agent keeps running and only
/// core may stop it.
#[test]
fn view_close_refuses_an_agent_session() {
    require_tmux!();
    let cli = Cli::new();
    cli.create("a");
    let output = cli.run(&["ui", "view", "close", "a"], &[], "");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("'a' is an agent's session"), "{stderr:?}");
    assert!(has_session(&cli, "a"));
    assert_ne!(state_of(&cli, "a"), "ended");
    assert!(cli.ok(&["ui", "view", "ls"]).is_empty());
}

/// Listing processes cleans up programs whose parent agent stopped.
#[test]
fn process_ls_closes_the_processes_of_a_stopped_agent() {
    require_tmux!();
    let cli = Cli::new();
    cli.create("a");
    cli.create("b");
    for (process, parent) in [("va", "a"), ("vb", "b")] {
        cli.ok(&[
            "process", "open", process, "--kind", "shell", "--parent", parent, "--", "sleep", "600",
        ]);
    }
    cli.ok(&[
        "process", "open", "free", "--kind", "shell", "--", "sleep", "600",
    ]);
    cli.ok(&["kill", "a"]);
    // A stopped agent still resolves, so a later process can name it; the listing closes it too.
    cli.ok(&[
        "process", "open", "va2", "--kind", "shell", "--parent", "a", "--", "sleep", "600",
    ]);
    let output = cli.run(&["process", "ls"], &[], "");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut listed: Vec<&str> = stdout
        .lines()
        .map(|line| line.split('\t').next().unwrap())
        .collect();
    listed.sort_unstable();
    assert_eq!(listed, ["b", "free", "vb"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("closed orphaned process 'va'"),
        "{stderr:?}"
    );
    assert!(
        stderr.contains("closed orphaned process 'va2'"),
        "{stderr:?}"
    );
    assert!(!has_session(&cli, "va"));
    assert!(!has_session(&cli, "va2"));
    assert!(has_session(&cli, "vb"));
    assert!(has_session(&cli, "free"));
}

/// The general kill command also accepts a managed program by name.
#[test]
fn kill_closes_a_process_by_name() {
    require_tmux!();
    let cli = Cli::new();
    cli.create("a");
    cli.ok(&[
        "process", "open", "s", "--kind", "shell", "--", "sleep", "600",
    ]);
    assert_eq!(cli.ok(&["kill", "s"]), "Killed 's'\n");
    assert!(!has_session(&cli, "s"));
}

/// `tx update`, then a server started from its conf so the kill script finds `@tx-bin` and
/// `@tx-arguments`.
fn installed_server(cli: &Cli) {
    cli.write_yaml("plugins:\n  assistant: { enabled: false }\n");
    cli.ok(&["update"]);
    let started = Command::new("tmux")
        .arg("-S")
        .arg(cli.sock())
        .arg("-f")
        .arg(cli.state().join("tmux.conf"))
        .args(["new-session", "-d", "-s", "probe", "sleep", "600"])
        .env_remove("TMUX")
        .output()
        .unwrap();
    assert!(started.status.success(), "{started:?}");
}

fn outer_screen(cli: &Cli) -> String {
    let captured = Command::new("tmux")
        .arg("-S")
        .arg(cli.outer_sock())
        .args(["capture-pane", "-p", "-t", "=outer:"])
        .env_remove("TMUX")
        .output()
        .unwrap();
    String::from_utf8_lossy(&captured.stdout).into_owned()
}

fn outer_send_keys(cli: &Cli, key: &str) {
    let sent = Command::new("tmux")
        .arg("-S")
        .arg(cli.outer_sock())
        .args(["send-keys", "-t", "=outer:", key])
        .env_remove("TMUX")
        .output()
        .unwrap();
    assert!(sent.status.success(), "{sent:?}");
}

/// Runs the installed prefix+X script against `view` the way the binding does, from inside the
/// server with a client attached to the view. In the background: the script's `confirm-before`
/// returns only once the prompt is answered.
fn press_prefix_x(cli: &Cli, view: &str) {
    let pane = pane_id_of(cli, view);
    let script = format!(
        "{} '{pane}' '{view}'",
        cli.state().join("bin/tmux-kill-tx-session").display()
    );
    let run = cli.tmux(&["run-shell", "-b", "-t", &pane, &script]);
    assert!(run.status.success(), "{run:?}");
}

fn attach_outer_client(cli: &Cli, view: &str) {
    cli.in_outer_pane(&format!(
        "TMUX= tmux -S {} attach -t ={view}",
        cli.sock().display()
    ));
    assert!(
        cli.wait_for(5, || cli
            .tmux_out(&["list-clients", "-F", "#{client_session}"])
            .lines()
            .any(|line| line == view)),
        "no client attached to {view}"
    );
}

#[test]
fn closing_a_view_keeps_the_process_it_was_showing_alive() {
    require_tmux!();
    let cli = Cli::new();
    cli.write_yaml("plugins:\n  assistant: { enabled: false }\n");
    cli.ok(&["update"]);
    cli.ok(&["ui", "view", "open", "review"]);
    cli.ok(&[
        "process", "open", "build", "--kind", "shell", "--", "sleep", "600",
    ]);
    let process_pane = pane_id_of(&cli, "build");
    attach_outer_client(&cli, "review");
    let client = |name| {
        cli.tmux_out(&[
            "list-clients",
            "-t",
            &format!("={name}"),
            "-F",
            "#{client_name}",
        ])
    };
    cli.ok(&[
        "_attach-into",
        &client("review"),
        "build",
        &pane_id_of(&cli, "review"),
    ]);
    assert!(cli.wait_for(5, || !client("build").is_empty()));
    assert_eq!(cli.ok(&["ui", "view", "ls"]), "review\n");
    let processes = cli.ok(&["process", "ls"]);
    assert_eq!(processes.lines().count(), 1);
    assert!(processes.starts_with("build\tshell\t"), "{processes}");
    cli.fails(&["ui", "view", "attach", "build"], 1);
    cli.fails(&["process", "close", "review"], 1);
    cli.ok(&["ui", "view", "close", "review"]);
    assert!(!has_session(&cli, "review"));
    assert_eq!(cli.ok(&["process", "ls"]), processes);
    assert_eq!(pane_id_of(&cli, "build"), process_pane);
}

#[test]
fn prefix_x_closes_a_shell_process_after_confirming() {
    require_tmux!();
    let cli = Cli::new();
    installed_server(&cli);
    cli.create("a");
    cli.ok(&[
        "process", "open", "qa-shell", "--kind", "shell", "--", "sleep", "600",
    ]);
    attach_outer_client(&cli, "qa-shell");
    press_prefix_x(&cli, "qa-shell");
    assert!(
        cli.wait_for(5, || outer_screen(&cli).contains("kill \"qa-shell\"")),
        "no confirmation prompt: {}",
        outer_screen(&cli)
    );
    outer_send_keys(&cli, "y");
    assert!(
        cli.wait_for(5, || !has_session(&cli, "qa-shell")),
        "the shell process is still there: {}",
        outer_screen(&cli)
    );
    assert_ne!(state_of(&cli, "a"), "ended");
    assert!(has_session(&cli, "probe"));
}

#[test]
fn prefix_x_refuses_the_home_view() {
    require_tmux!();
    let cli = Cli::new();
    installed_server(&cli);
    cli.ok(&["ui", "view", "open", "home"]);
    assert_eq!(cli.ok(&["view", "ls"]), "home\n");
    assert!(
        cli.fails(&["process", "close", "home"], 1)
            .contains("tx ui view close")
    );
    attach_outer_client(&cli, "home");
    press_prefix_x(&cli, "home");
    assert!(
        cli.wait_for(5, || outer_screen(&cli).contains("is a view")),
        "no refusal shown: {}",
        outer_screen(&cli)
    );
    outer_send_keys(&cli, "y");
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(has_session(&cli, "home"), "the home view was closed");
}

#[test]
fn ui_lists_the_view_subcommand_in_its_usage() {
    let cli = Cli::new();
    let usage = cli.fails(&["ui"], 2);
    assert!(usage.contains("view <attach|ls|open|close>"), "{usage}");
    let help = cli.ok(&["ui", "view"]);
    assert_eq!(help, cli.ok(&["view", "--help"]));
    for action in ["attach", "ls", "open", "close"] {
        assert!(help.contains(action), "{help}");
    }
}

/// The one row of `layouts` in `tx plugins --json`.
fn layouts_row(cli: &Cli) -> serde_json::Value {
    let rows: serde_json::Value = serde_json::from_str(&cli.ok(&["plugins", "--json"])).unwrap();
    let found: Vec<&serde_json::Value> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["id"] == "layouts")
        .collect();
    assert_eq!(found.len(), 1, "{rows}");
    found[0].clone()
}

/// A two-pane layout `demo`, then `tx layout check demo` traced: its output, and the trace.
fn traced_layout_check(cli: &Cli) -> (String, String) {
    let file = cli.ok(&["layout", "path", "demo"]);
    let file = std::path::Path::new(file.trim());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(
        file,
        "panes:\n  - agent: developer\n  - split: below\n    of: 0\n    size: 30%\n",
    )
    .unwrap();
    let trace = cli.dir.path().join("trace");
    let output = cli.run(
        &["layout", "check", "demo"],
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
fn the_layouts_bundle_is_the_shipped_plugin_and_its_verb_is_its_program() {
    let cli = Cli::new();
    let bundle = common_cli::shipped().join("layouts");
    let row = layouts_row(&cli);
    assert_eq!(row["origin"], "shipped");
    assert_eq!(row["directory"], bundle.to_str().unwrap());
    assert_eq!(row["tier"], "ui");
    assert_eq!(row["requires"], serde_json::json!(["ui"]));
    assert_eq!(row["needs"], serde_json::json!(["git"]));
    assert_eq!(row["verbs"], serde_json::json!(["layout"]));
    let help = cli.ok(&["help"]);
    assert_eq!(
        help.lines()
            .filter(|line| line.starts_with("  layout "))
            .count(),
        1,
        "{help}"
    );
    let (output, trace) = traced_layout_check(&cli);
    assert_eq!(output, "demo ok: 2 panes\n");
    assert_eq!(
        trace,
        format!(
            "verb\tlayouts\t{}\n",
            bundle.join("bin/tx-layouts").display()
        )
    );
}
