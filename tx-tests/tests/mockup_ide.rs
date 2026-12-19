//! Cross-plugin check: `mockup` + `ide` (`ui view ls`) + `engine-claude` agent round.

use tx_tests::Cli;

fn has_view(cli: &Cli) -> bool {
    cli.tmux(&["has-session", "-t", "=mockup-a"])
        .status
        .success()
}

/// The round the `tx-mockup` skill describes, run by the agent itself: no `--for`, and `tx` is
/// the one its session is told about.
/// `tx create` starts the session before it saves the record, so the stand-in waits for its
/// record before the round, as a real engine's start-up does.
#[test]
fn the_round_works_from_inside_an_agents_session() {
    tx_tests::require_tmux!();
    let cli = Cli::shipped();
    let checkout = cli.repository("a");
    let path = cli.shim_path(&[(
        "claude",
        "until \"$TX_BIN\" show \"$TX_SESSION_ID\" > /dev/null 2>&1; do sleep 0.1; done; \
         \"$TX_BIN\" mockup start --project \"$PWD\" > start.out 2> start.err; \
         \"$TX_BIN\" mockup show > show.out 2> show.err; echo done > round.done; exec sleep 60",
    )]);
    let output = cli.run(
        &[
            "create",
            "a",
            "--cwd",
            checkout.to_str().unwrap(),
            "--engine",
            "claude",
            "--prompt",
            "start",
        ],
        &[("PATH", path.as_str())],
        "",
    );
    assert!(output.status.success(), "{output:?}");
    let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let worktree = tx_tests::cwd_of(&cli, "a");
    assert!(
        cli.wait_for(10, || worktree.join("round.done").exists()),
        "the agent never finished the round"
    );
    let read = |name: &str| std::fs::read_to_string(worktree.join(name)).unwrap();
    assert_eq!(read("start.err"), "");
    let started: serde_json::Value = serde_json::from_str(read("start.out").trim()).unwrap();
    assert_eq!(started["view"], "mockup-a");
    let session_dir = worktree.join(".superpowers/mockup").join(&id);
    assert_eq!(
        started["content_dir"],
        session_dir.join("content").to_str().unwrap()
    );
    assert_eq!(read("show.err"), "");
    assert_eq!(read("show.out"), "mockup ready in process mockup-a\n");
    assert!(has_view(&cli));
    let views = cli.ok(&["process", "ls"]);
    assert!(views.contains("mockup-a"), "{views}");
}
