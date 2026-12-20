//! Processes and views through the binary: `tx process open|ls|close`, `tx ui view`,
//! the guard on an agent's session, and independent view/process lifetimes.

use tx_tests::{Cli, pane_id_of, state_of};

fn session_option(cli: &Cli, session: &str, option: &str) -> String {
    cli.tmux_out(&["show-options", "-vqt", &format!("={session}:"), option])
}

fn has_session(cli: &Cli, name: &str) -> bool {
    cli.tmux(&["has-session", "-t", &format!("={name}")])
        .status
        .success()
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
fn process_open_ls_and_close() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["ui"]);
    let id = cli.create_fake("a");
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
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["ui"]);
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
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["ui"]);
    cli.create_fake("a");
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
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["ui"]);
    cli.create_fake("a");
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
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["ui"]);
    cli.create_fake("a");
    cli.create_fake("b");
    for (process, parent) in [("va", "a"), ("vb", "b")] {
        cli.ok(&[
            "process", "open", process, "--kind", "shell", "--parent", parent, "--", "sleep", "600",
        ]);
    }
    cli.ok(&[
        "process", "open", "free", "--kind", "shell", "--", "sleep", "600",
    ]);
    cli.ok(&["stop", "a"]);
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

#[test]
fn closing_a_view_keeps_the_process_it_was_showing_alive() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins(&["ui"]);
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
fn ui_lists_the_view_subcommand_in_its_usage() {
    let cli = Cli::with_plugins(&["ui"]);
    let usage = cli.fails(&["ui"], 2);
    assert!(usage.contains("view <attach|ls|open|close>"), "{usage}");
    let help = cli.ok(&["ui", "view"]);
    assert_eq!(help, cli.ok(&["view", "--help"]));
    for action in ["attach", "ls", "open", "close"] {
        assert!(help.contains(action), "{help}");
    }
}
