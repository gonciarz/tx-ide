//! `timeline` + `ide` integration: prefix+T opening the resident popup and `q` detaching.

use std::process::{Command, Output};

use tx_tests::{Cli, cwd_of};

fn outer(cli: &Cli, args: &[&str]) -> Output {
    Command::new("tmux")
        .arg("-S")
        .arg(cli.outer_sock())
        .args(["-f", "/dev/null"])
        .args(args)
        .env_remove("TMUX")
        .output()
        .unwrap()
}

fn client_sessions(cli: &Cli) -> Vec<String> {
    let mut sessions: Vec<String> = cli
        .tmux_out(&["list-clients", "-F", "#{client_session}"])
        .lines()
        .map(str::to_owned)
        .collect();
    sessions.sort();
    sessions
}

#[test]
fn prefix_shift_t_opens_the_resident_popup_and_q_detaches() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    // The menu would pop up on this first attach and take the keys.
    cli.write_yaml("plugins:\n  assistant: { enabled: false }\n  home: { enabled: false }\n");
    cli.ok(&["update"]);
    let conf = cli.state().join("tmux.conf");
    let started = Command::new("tmux")
        .arg("-S")
        .arg(cli.sock())
        .arg("-f")
        .arg(&conf)
        .args([
            "new-session",
            "-d",
            "-s",
            "home",
            "-x",
            "120",
            "-y",
            "40",
            "sh",
        ])
        .env_remove("TMUX")
        .output()
        .unwrap();
    assert!(started.status.success(), "{started:?}");
    assert!(
        cli.wait_for(5, || cli
            .tmux_out(&["list-keys", "-T", "prefix", "T"])
            .contains("_timeline-open")),
        "prefix+T never bound"
    );
    let sock = cli.sock().display().to_string();
    cli.in_outer_pane(&format!("TMUX= tmux -S {sock} attach -t =home"));
    let settled = |want: &[&str]| cli.wait_for(10, || client_sessions(&cli) == want);
    assert!(settled(&["home"]), "{:?}", client_sessions(&cli));

    let press = |keys: &[&str]| {
        let mut args = vec!["send-keys", "-t", "=outer:"];
        args.extend_from_slice(keys);
        assert!(outer(&cli, &args).status.success());
    };
    press(&["C-a", "T"]);
    assert!(
        settled(&["home", "tx-timeline"]),
        "the popup never attached the resident: {:?}",
        client_sessions(&cli)
    );
    assert_eq!(
        cli.tmux_out(&["show-options", "-vt", "=tx-timeline:", "@tx-view"]),
        "1"
    );
    let resident = cli.tmux_out(&["list-panes", "-t", "=tx-timeline:", "-F", "#{pane_pid}"]);
    // The resident is drawing: its axis carries the clock.
    assert!(
        cli.wait_for(10, || cli
            .tmux_out(&["capture-pane", "-p", "-t", "=tx-timeline:"])
            .contains("now ")),
        "{}",
        cli.tmux_out(&["capture-pane", "-p", "-t", "=tx-timeline:"])
    );

    press(&["q"]);
    assert!(
        settled(&["home"]),
        "q did not detach the popup: {:?}",
        client_sessions(&cli)
    );
    assert!(
        cli.tmux(&["has-session", "-t", "=tx-timeline"])
            .status
            .success(),
        "the resident stays warm"
    );

    // Reopen on a shorter terminal. The bottom row belongs to the outer tx status
    // line, and the resident must fit inside both rows of the popup border.
    for (option, value) in [("status", "on"), ("status-format[0]", "STATUS-VISIBLE")] {
        assert!(
            cli.tmux(&["set-option", "-t", "=home:", option, value])
                .status
                .success()
        );
    }
    assert!(
        outer(&cli, &["resize-window", "-t", "=outer:", "-y", "16"])
            .status
            .success()
    );
    assert!(cli.wait_for(5, || cli.tmux_out(&[
        "list-clients",
        "-F",
        "#{client_height}"
    ]) == "16"));
    press(&["C-a", "T"]);
    assert!(
        settled(&["home", "tx-timeline"]),
        "{:?}",
        client_sessions(&cli)
    );
    assert_eq!(
        cli.tmux_out(&["list-panes", "-t", "=tx-timeline:", "-F", "#{pane_pid}"]),
        resident,
        "the second popup reuses the same resident"
    );
    assert!(
        cli.wait_for(5, || {
            let screen = outer(&cli, &["capture-pane", "-p", "-t", "=outer:"]);
            let text = String::from_utf8_lossy(&screen.stdout);
            text.contains("Timeline")
                && text.lines().last() == Some("STATUS-VISIBLE")
                && cli.tmux_out(&["list-panes", "-t", "=tx-timeline:", "-F", "#{pane_height}"])
                    == "13"
        }),
        "the 16-row client must show the timeline and status line together"
    );
    press(&["q"]);
    assert!(settled(&["home"]), "{:?}", client_sessions(&cli));
    outer(&cli, &["kill-server"]);
}

/// The preview of the timeline attaches a client of its own to size the agent. It must stay out
/// of the way: messages are submitted, and no input box opens for it.
#[test]
fn a_previewed_agent_takes_messages_and_gets_no_input_box() {
    tx_tests::require_tmux!();
    let cli = Cli::with_plugins_and_fake_engine(&["ui", "timeline", "input-box"]);
    let repository = cli.repository("shown");
    let id = cli.ok(&[
        "create",
        "shown",
        "--cwd",
        repository.to_str().unwrap(),
        "--engine",
        "fake",
        "--option",
        "mode=capture",
        "--prompt",
        "start",
    ]);
    let id = id.trim();
    let size = || {
        cli.tmux_out(&[
            "display-message",
            "-p",
            "-t",
            "=shown:",
            "#{window_width}x#{window_height}",
        ])
    };
    let clients = |format: &str| cli.tmux_out(&["list-clients", "-t", "=shown", "-F", format]);
    let has_box = || {
        !cli.tmux_out(&["show-options", "-vt", "=shown:", "@tx-input-box-win"])
            .is_empty()
    };

    cli.ok(&["timeline", "peek", "--open"]);
    cli.tmux(&[
        "resize-window",
        "-t",
        "=timeline-peek:",
        "-x",
        "97",
        "-y",
        "31",
    ]);
    let focus = format!(r#"{{"name":"shown","sid":"{id}","live":true}}"#);
    cli.tmux(&["set-option", "-g", "@tx-timeline-focus", &focus]);
    assert!(
        cli.wait_for(10, || size() == "97x31"),
        "the preview never sized the agent: {} {}",
        size(),
        clients("#{client_flags}")
    );
    let flags = clients("#{client_flags}");
    assert!(!flags.contains("read-only"), "{flags}");

    cli.ok(&["send", "shown", "hello"]);
    let typed = cwd_of(&cli, "shown").join("input.txt");
    let received = || std::fs::read_to_string(&typed).unwrap_or_default();
    assert!(
        cli.wait_for(5, || received() == "<from-user>hello</from-user>\n"),
        "{:?}",
        received()
    );

    let sock = cli.sock().display().to_string();
    cli.ok(&["_input-box-hook", &sock, &clients("#{client_name}")]);
    assert!(!has_box(), "an input box opened for the preview");

    cli.tmux(&["kill-session", "-t", "=timeline-peek"]);
    assert!(cli.wait_for(5, || clients("#{client_name}").is_empty()));

    // The same hook does open one for the operator's terminal.
    cli.in_outer_pane(&format!("TMUX= tmux -S {sock} attach -t =shown"));
    assert!(cli.wait_for(5, || !clients("#{client_tty}").is_empty()));
    cli.ok(&["_input-box-hook", &sock, &clients("#{client_name}")]);
    assert!(has_box(), "no input box opened for a terminal");
    outer(&cli, &["kill-server"]);
}
