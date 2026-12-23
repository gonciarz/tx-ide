//! The kill plugin through the binary: `tx kill`, and the plugin switch.

use std::process::Command;

use tx_tests::{Cli, state_of};

#[test]
fn kill_unknown_exits_1() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["kill"]);
    cli.create_fake("a");
    let output = cli.run(&["kill", "nope"], &[], "");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "session 'nope' not found\n"
    );
    assert!(output.stdout.is_empty());
}

#[test]
fn kill_stops_and_reports() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["kill"]);
    cli.create_fake("a");
    assert_eq!(cli.ok(&["kill", "a"]), "Killed 'a'\n");
    assert_eq!(state_of(&cli, "a"), "ended");
}

#[test]
fn kill_view_home_without_record() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["kill"]);
    cli.create_fake("a");
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "Views"])
            .status
            .success()
    );
    assert!(
        cli.tmux(&["set-option", "-t", "=Views:", "@tx-view", "1"])
            .status
            .success()
    );
    assert_eq!(cli.ok(&["kill", "Views"]), "Killed 'Views'\n");
    assert!(!cli.tmux(&["has-session", "-t", "=Views"]).status.success());
}

#[test]
fn kill_does_not_touch_plain_tmux_sessions() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["kill"]);
    cli.create_fake("a");
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "plain"])
            .status
            .success()
    );
    assert_eq!(cli.run(&["kill", "plain"], &[], "").status.code(), Some(1));
    assert!(cli.tmux(&["has-session", "-t", "=plain"]).status.success());
}

#[test]
fn kill_view_home_reports_a_failed_kill() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["kill"]);
    cli.create_fake("a");
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "Views"])
            .status
            .success()
    );
    assert!(
        cli.tmux(&["set-option", "-t", "=Views:", "@tx-view", "1"])
            .status
            .success()
    );
    let real =
        String::from_utf8(Command::new("which").arg("tmux").output().unwrap().stdout).unwrap();
    let shim_dir = cli.dir.path().join("shim");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let shim = shim_dir.join("tmux");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = kill-session ] && exit 1; done\nexec {} \"$@\"\n",
            real.trim()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        shim_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = cli.run(&["kill", "Views"], &[("PATH", &path)], "");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "{:?}", output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("kill-session"), "{stderr:?}");
    assert!(cli.tmux(&["has-session", "-t", "=Views"]).status.success());
}

/// The guard: a session core marked `@tx-id` whose record is gone is still never killed here.
#[test]
fn kill_refuses_an_agent_session_without_a_record() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["kill"]);
    cli.create_fake("a");
    assert!(
        cli.tmux(&["new-session", "-d", "-s", "ghost", "sleep", "60"])
            .status
            .success()
    );
    assert!(
        cli.tmux(&["set-option", "-t", "=ghost:", "@tx-id", "0000-forgotten"])
            .status
            .success()
    );
    let output = cli.run(&["kill", "ghost"], &[], "");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("'ghost' is an agent's session"),
        "{stderr:?}"
    );
    assert!(cli.tmux(&["has-session", "-t", "=ghost"]).status.success());
}

/// A sandbox with the remote host `rbox`, reached through a stand-in `ssh` that knows one agent,
/// `worker` with id `a1`, and logs the stops it is asked for.
struct RemoteHost {
    cli: Cli,
    path: String,
}

impl RemoteHost {
    fn new(agent_state: &str, stop: &str) -> Self {
        let cli = Cli::with_plugins_and_fake_engine(&["kill", "remote", "ui"]);
        cli.create_fake("local");
        cli.write_yaml("remotes:\n  rbox: { ssh: rbox.example }\n");
        let record = format!(
            r#"{{"version": 2, "id": "a1", "name": "worker", "engine": "claude", "working_directory": "/repo", "roles": [], "state": "{agent_state}", "created_at": 1.0, "last_modified_at": 1.0, "tags": []}}"#
        );
        let path = cli.shim_path(&[(
            "ssh",
            &format!(
                r#"case "$*" in
  *"-O check"*|*tx_program=*) exit 1 ;;
  *show*) echo '{record}' ;;
  *stop*) echo "$*" >> '{}'; {stop} ;;
esac"#,
                cli.state().join("stops").display()
            ),
        )]);
        Self { cli, path }
    }

    fn open_session(&self, session: &str, options: &[(&str, &str)]) {
        self.cli
            .tmux_out(&["new-session", "-d", "-s", session, "sleep", "60"]);
        let marks = [("@tx-view", "1"), ("@tx-view-kind", "remote")];
        for (option, value) in marks.iter().chain(options) {
            self.cli
                .tmux_out(&["set-option", "-t", &format!("={session}:"), option, value]);
        }
    }

    fn kill(&self, token: &str) -> std::process::Output {
        self.cli.run(&["kill", token], &[("PATH", &self.path)], "")
    }

    fn stops(&self) -> String {
        std::fs::read_to_string(self.cli.state().join("stops")).unwrap_or_default()
    }

    fn has_session(&self, name: &str) -> bool {
        self.cli
            .tmux(&["has-session", "-t", &format!("={name}")])
            .status
            .success()
    }
}

impl Drop for RemoteHost {
    fn drop(&mut self) {
        self.cli.end_background_programs();
    }
}

#[test]
fn kill_stops_the_agent_behind_a_proxy_even_after_a_rename() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let remote = RemoteHost::new("idle", "exit 0");
    remote.open_session(
        "old-name@rbox",
        &[
            ("@tx-remote-host", "rbox"),
            ("@tx-remote-agent", "old-name"),
            ("@tx-remote-agent-id", "a1"),
        ],
    );
    let output = remote.kill("old-name@rbox");
    assert!(output.status.success(), "{output:?}");
    assert!(remote.stops().contains("a1"), "{:?}", remote.stops());
    assert!(!remote.has_session("old-name@rbox"));
}

#[test]
fn kill_stops_the_agent_behind_a_proxy_that_carries_no_agent_id() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let remote = RemoteHost::new("idle", "exit 0");
    remote.open_session(
        "worker@rbox",
        &[("@tx-remote-host", "rbox"), ("@tx-remote-agent", "worker")],
    );
    let output = remote.kill("worker@rbox");
    assert!(output.status.success(), "{output:?}");
    assert!(remote.stops().contains("a1"), "{:?}", remote.stops());
    assert!(!remote.has_session("worker@rbox"));
}

#[test]
fn kill_closes_the_proxy_of_an_agent_that_already_ended() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let remote = RemoteHost::new("ended", "echo 'not running' >&2; exit 1");
    remote.open_session(
        "worker@rbox",
        &[
            ("@tx-remote-host", "rbox"),
            ("@tx-remote-agent", "worker"),
            ("@tx-remote-agent-id", "a1"),
        ],
    );
    let output = remote.kill("worker@rbox");
    assert!(output.status.success(), "{output:?}");
    assert!(!remote.has_session("worker@rbox"));
}

#[test]
fn kill_keeps_the_proxy_when_the_remote_stop_fails() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let remote = RemoteHost::new("idle", "echo 'host is on fire' >&2; exit 1");
    remote.open_session(
        "worker@rbox",
        &[
            ("@tx-remote-host", "rbox"),
            ("@tx-remote-agent", "worker"),
            ("@tx-remote-agent-id", "a1"),
        ],
    );
    let output = remote.kill("worker@rbox");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("host is on fire"), "{stderr:?}");
    assert!(remote.has_session("worker@rbox"));
}

#[test]
fn kill_closes_a_local_program_named_like_a_proxy_locally() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let remote = RemoteHost::new("idle", "exit 0");
    remote.open_session("worker@rbox", &[("@tx-view-kind", "shell")]);
    let output = remote.kill("worker@rbox");
    assert!(output.status.success(), "{output:?}");
    assert!(!remote.has_session("worker@rbox"));
    assert_eq!(remote.stops(), "");
}

#[test]
fn kill_is_listed_active() {
    let cli = Cli::with_plugins(&["kill"]);
    assert!(
        cli.ok(&["plugins"])
            .lines()
            .any(|line| line == "kill\tactive"),
        "{}",
        cli.ok(&["plugins"])
    );
}

#[test]
fn disabled_kill_hides_the_verb() {
    let cli = Cli::with_plugins(&["kill"]);
    cli.write_yaml("plugins:\n  kill: { enabled: false }\n");
    cli.fails(&["kill", "x"], 2);
    assert!(
        cli.ok(&["plugins"])
            .lines()
            .any(|line| line == "kill\tdisabled"),
        "{}",
        cli.ok(&["plugins"])
    );
}
