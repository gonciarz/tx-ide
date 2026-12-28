//! `kill` + `ui` views/processes integration: `tx kill <process>` and prefix+X.

use std::process::Command;

use tx_tests::{Cli, pane_id_of, state_of};

fn has_session(cli: &Cli, name: &str) -> bool {
    cli.tmux(&["has-session", "-t", &format!("={name}")])
        .status
        .success()
}

/// The general kill command also accepts a managed program by name.
#[test]
fn kill_closes_a_process_by_name() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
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
fn prefix_x_closes_a_shell_process_after_confirming() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    installed_server(&cli);
    cli.create("a");
    cli.ok(&[
        "process", "open", "qa-shell", "--kind", "shell", "--", "sleep", "600",
    ]);
    attach_outer_client(&cli, "qa-shell");
    press_prefix_x(&cli, "qa-shell");
    assert!(
        cli.wait_for(5, || {
            outer_screen(&cli).contains("Kill \"qa-shell\"? [ctrl-y/N]")
        }),
        "no confirmation prompt: {}",
        outer_screen(&cli)
    );
    // Plain `y` cancels and leaves the session running.
    outer_send_keys(&cli, "y");
    assert!(
        cli.wait_for(5, || !outer_screen(&cli).contains("Kill \"qa-shell\"?")),
        "popup did not close on y: {}",
        outer_screen(&cli)
    );
    assert!(has_session(&cli, "qa-shell"), "plain y closed the session");

    // Ctrl-Y confirms and stops the session.
    press_prefix_x(&cli, "qa-shell");
    assert!(
        cli.wait_for(5, || {
            outer_screen(&cli).contains("Kill \"qa-shell\"? [ctrl-y/N]")
        }),
        "no confirmation prompt: {}",
        outer_screen(&cli)
    );
    outer_send_keys(&cli, "C-y");
    assert!(
        cli.wait_for(5, || !has_session(&cli, "qa-shell")),
        "the shell process is still there: {}",
        outer_screen(&cli)
    );
    assert_ne!(state_of(&cli, "a"), "ended");
    assert!(has_session(&cli, "probe"));
}

#[test]
fn prefix_x_shows_why_a_remote_agent_did_not_stop_until_dismissed() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    installed_server(&cli);
    cli.write_yaml(
        "plugins:\n  assistant: { enabled: false }\nremotes:\n  rbox: { ssh: rbox.example }\n",
    );
    let path = cli.shim_path(&[("ssh", "sleep 3; echo 'host is down' >&2; exit 255")]);
    cli.tmux_out(&["set-environment", "-g", "PATH", &path]);
    cli.tmux_out(&["new-session", "-d", "-s", "worker@rbox", "cat"]);
    for (option, value) in [
        ("@tx-view", "1"),
        ("@tx-view-kind", "remote"),
        ("@tx-remote-host", "rbox"),
        ("@tx-remote-agent", "worker"),
    ] {
        cli.tmux_out(&["set-option", "-t", "=worker@rbox:", option, value]);
    }
    attach_outer_client(&cli, "worker@rbox");
    // The key itself: run in the background, the script could not hold up the keys typed after it.
    assert!(
        cli.wait_for(5, || cli
            .tmux_out(&["list-keys", "-T", "prefix"])
            .contains("tmux-kill-tx-session")),
        "prefix+X is not bound"
    );
    outer_send_keys(
        &cli,
        cli.tmux_out(&["show-options", "-gv", "prefix"]).trim(),
    );
    outer_send_keys(&cli, "X");
    assert!(
        cli.wait_for(5, || {
            outer_screen(&cli).contains("Kill \"rbox:worker\"? [ctrl-y/N]")
        }),
        "no confirmation prompt: {}",
        outer_screen(&cli)
    );
    outer_send_keys(&cli, "C-y");
    assert!(
        cli.wait_for(5, || !outer_screen(&cli).contains("Kill \"rbox:worker\"?")),
        "popup did not close after Ctrl-Y: {}",
        outer_screen(&cli)
    );
    outer_send_keys(&cli, "typed");
    assert!(
        cli.wait_for(2, || outer_screen(&cli).contains("typed")),
        "the terminal takes no input while the host does not answer: {}",
        outer_screen(&cli)
    );
    assert!(
        cli.wait_for(5, || outer_screen(&cli).contains("host is down")),
        "no error shown: {}",
        outer_screen(&cli)
    );
    // Longer than a status-line message lasts.
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(
        outer_screen(&cli).contains("host is down"),
        "the error went away: {}",
        outer_screen(&cli)
    );
    assert!(has_session(&cli, "worker@rbox"));
    outer_send_keys(&cli, "q");
    assert!(
        cli.wait_for(5, || !outer_screen(&cli).contains("host is down")),
        "the error was not dismissed: {}",
        outer_screen(&cli)
    );
}

#[test]
fn prefix_x_refuses_the_home_view() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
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
    outer_send_keys(&cli, "C-y");
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(has_session(&cli, "home"), "the home view was closed");
}

#[test]
fn prefix_x_refuses_tx_assistant_local_and_remote_proxy() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    installed_server(&cli);
    cli.create("tx-assistant");
    attach_outer_client(&cli, "tx-assistant");
    press_prefix_x(&cli, "tx-assistant");
    assert!(
        cli.wait_for(5, || outer_screen(&cli).contains("is guarded")),
        "no refusal shown for tx-assistant: {}",
        outer_screen(&cli)
    );
    outer_send_keys(&cli, "C-y");
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert_ne!(
        state_of(&cli, "tx-assistant"),
        "ended",
        "tx-assistant was stopped"
    );

    cli.tmux_out(&["new-session", "-d", "-s", "tx-assistant@rbox", "sleep", "60"]);
    for (option, value) in [
        ("@tx-view", "1"),
        ("@tx-view-kind", "remote"),
        ("@tx-remote-host", "rbox"),
        ("@tx-remote-agent", "tx-assistant"),
        ("@tx-remote-agent-id", "ra1"),
    ] {
        cli.tmux_out(&["set-option", "-t", "=tx-assistant@rbox:", option, value]);
    }
    cli.tmux_out(&["switch-client", "-t", "=tx-assistant@rbox"]);
    assert!(
        cli.wait_for(5, || cli
            .tmux_out(&["list-clients", "-F", "#{client_session}"])
            .lines()
            .any(|line| line == "tx-assistant@rbox")),
        "client did not switch to remote assistant proxy"
    );
    press_prefix_x(&cli, "tx-assistant@rbox");
    assert!(
        cli.wait_for(5, || outer_screen(&cli).contains("is guarded")),
        "no refusal shown for remote tx-assistant proxy: {}",
        outer_screen(&cli)
    );
    outer_send_keys(&cli, "C-y");
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert!(
        has_session(&cli, "tx-assistant@rbox"),
        "remote tx-assistant proxy was closed"
    );
}
