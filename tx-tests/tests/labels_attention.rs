//! Cross-plugin check: `labels` pane-border rendering of `attention` / `engine-claude` hook state.

use std::process::Command;

use tx_tests::{Cli, pane_id_of};

#[test]
fn pane_label_shows_nested_session_attention_mark() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    let inner = cli.create("inner");
    cli.ok(&["tag", "inner", "t1"]);
    // An interactive shell that reads none of the operator's rc files.
    let shell = if Command::new("zsh").arg("-c").arg(":").output().is_ok() {
        "zsh -f"
    } else {
        "sh"
    };
    // An agent whose `claude` is that shell: a pane a nested attach can be typed into.
    let cwd = cli.repository("outer");
    let path = cli.shim_path(&[("claude", &format!("exec {shell}"))]);
    let output = cli.run(
        &[
            "create",
            "outer",
            "--cwd",
            cwd.to_str().unwrap(),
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
    // Stopped on the operator: the resting age stands behind a mark.
    for (event, payload) in [
        ("UserPromptSubmit", "{}"),
        (
            "PermissionRequest",
            r#"{"tool_name":"AskUserQuestion","tool_input":{"questions":[]}}"#,
        ),
    ] {
        let output = cli.txi(&["hook", event], &[("TX_SESSION_ID", &inner)], payload);
        assert!(output.status.success(), "{event}: {output:?}");
    }
    let label = cli.ok(&["_pane-label", &pane]);
    assert!(label.contains("▲#[default] "), "{label:?}");
    assert!(label.contains("needs you 0m#[default]"), "{label:?}");
    cli.ok(&["stop", "outer"]);
}
