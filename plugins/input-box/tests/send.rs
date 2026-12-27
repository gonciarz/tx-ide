//! What the composer types into an agent's pane, in a real tmux.

use tx_tests::{Cli, pane_id_of};

/// The operator scrolls back to read, then opens the box: tmux would take the bytes for its copy
/// mode, and the composer would wait on it for ever.
#[test]
fn a_message_reaches_an_agent_that_was_scrolled_back() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["input-box"]);
    cli.create_fake("a");
    let agent = pane_id_of(&cli, "a");
    let received = cli.dir.path().join("received");
    let script = format!(
        "seq 200; stty raw -echo; exec cat -u > '{}'",
        received.display()
    );
    cli.tmux_out(&["respawn-pane", "-k", "-t", &agent, &script]);
    assert!(cli.wait_for(10, || received.exists()));
    cli.tmux_out(&["copy-mode", "-t", &agent]);

    cli.ok(&["input-box", "open", "a"]);
    let composer = || {
        cli.tmux_out(&[
            "list-panes",
            "-s",
            "-t",
            "=a:",
            "-F",
            "#{pane_id} #{pane_start_command}",
        ])
        .lines()
        .find(|line| line.contains("_input-box-editor"))
        .and_then(|line| line.split_once(' '))
        .map(|(pane, _)| pane.to_owned())
    };
    assert!(
        cli.wait_for(10, || composer().is_some_and(|pane| cli
            .tmux_out(&["capture-pane", "-p", "-t", &pane])
            .contains('❯'))),
        "the composer never started"
    );
    let composer = composer().unwrap();
    cli.tmux_out(&["send-keys", "-t", &composer, "-l", "hello"]);
    cli.tmux_out(&["send-keys", "-t", &composer, "Enter"]);

    let read = || std::fs::read(&received).unwrap_or_default();
    cli.wait_for(5, || read().ends_with(b"\r"));
    assert_eq!(read(), b"\x1b[200~hello\x1b[201~\r");
}
