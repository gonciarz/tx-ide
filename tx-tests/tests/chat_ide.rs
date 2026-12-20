//! Cross-plugin check: `chat` + `ide` key binding via `tx update`.

use tx_tests::Cli;

#[test]
fn update_binds_prefix_f() {
    tx_tests::require_tmux!();
    use std::os::unix::fs::PermissionsExt;
    let cli = Cli::shipped();
    cli.ok(&["update"]);
    let state = cli.state();
    let script = state.join("bin/tmux-fork-tx-session");
    assert_eq!(
        std::fs::metadata(&script).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let fragment = std::fs::read_to_string(state.join("keys/chat.tmux")).unwrap();
    assert_eq!(fragment.lines().nth(1), Some("# keys: fork"));
    let conf = state.join("tmux.conf");
    let server = |args: &[&str]| {
        std::process::Command::new("tmux")
            .arg("-S")
            .arg(cli.sock())
            .arg("-f")
            .arg(&conf)
            .args(args)
            .env_remove("TMUX")
            .output()
            .unwrap()
    };
    assert!(
        server(&["new-session", "-d", "-s", "probe", "sleep", "60"])
            .status
            .success()
    );
    assert!(
        cli.wait_for(5, || {
            cli.tmux_out(&["list-keys", "-T", "prefix", "f"])
                .contains("tmux-fork-tx-session")
        }),
        "prefix+f never bound"
    );
    cli.write_yaml("plugins:\n  chat: { enabled: false }\n");
    cli.ok(&["update"]);
    assert!(!state.join("keys/chat.tmux").exists());
    assert!(!state.join("bin/tmux-fork-tx-session").exists());
    assert!(
        !cli.tmux_out(&["list-keys", "-T", "prefix", "f"])
            .contains("tmux-fork-tx-session")
    );
}
