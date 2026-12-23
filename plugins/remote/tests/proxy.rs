//! The life of a proxy session, against a second sandbox that stands in for the remote host: a
//! stand-in `ssh` runs there what it is given.

use std::process::{Child, Command, Stdio};

use tx_tests::{Cli, pane_id_of, shim_path_in, tx_bin};

const PROXY: &str = "worker@rbox";

/// A local sandbox with an open, connected proxy of the agent `worker` on the host `rbox`.
struct Proxied {
    local: Cli,
    remote: Cli,
    path: String,
}

impl Proxied {
    fn open() -> Self {
        let remote = Cli::with_plugins_and_fake_engine(&[]);
        remote.create_fake("worker");
        let programs = remote.state().join("programs");
        shim_path_in(
            &programs,
            &[(
                "remote-tx",
                &format!(
                    "unset TX_SESSION_ID; exec {} {} {} \"$@\"",
                    tx_bin().display(),
                    remote.arguments(),
                    remote
                        .role_flags()
                        .iter()
                        .map(|flag| flag.to_string_lossy())
                        .collect::<Vec<_>>()
                        .join(" ")
                ),
            )],
        );
        let local = Cli::with_plugins(&["remote", "ui"]);
        local.write_yaml(&format!(
            "remotes:\n  rbox: {{ ssh: rbox.example, tx: {} }}\n",
            programs.join("remote-tx").display()
        ));
        // No event stream (`tx_program=`): what closes a proxy here is the proxy itself.
        let path = local.shim_path(&[(
            "ssh",
            r#"case "$*" in *"-O check"*|*tx_program=*) exit 1 ;; esac
while [ "$1" != "--" ]; do shift; done
shift 2
unset TMUX TMUX_PANE
SHELL=/bin/sh exec /bin/sh -c "$*""#,
        )]);
        let proxied = Self {
            local,
            remote,
            path,
        };
        let opened = proxied.tx_remote(&["open", "rbox:worker", "--detach"]);
        assert!(opened.status.success(), "{opened:?}");
        proxied.wait_for_state("connected");
        proxied
    }

    fn tx_remote(&self, arguments: &[&str]) -> std::process::Output {
        self.local.run(
            &[&["remote"], arguments].concat(),
            &[("PATH", &self.path)],
            "",
        )
    }

    fn option(&self, option: &str) -> String {
        let shown = self
            .local
            .tmux(&["show-options", "-vqt", &format!("={PROXY}:"), option]);
        String::from_utf8_lossy(&shown.stdout).trim().to_owned()
    }

    fn state(&self) -> String {
        self.option("@tx-remote-state")
    }

    /// Stops the agent on its host and waits until its proxy only stays for the viewer.
    fn end_agent_under_viewer(&self) {
        self.remote.ok(&["stop", "worker"]);
        self.wait_for_state("ended");
        assert!(
            self.local
                .wait_for(5, || self.option("destroy-unattached") == "on")
        );
    }

    fn wait_for_state(&self, state: &str) {
        assert!(
            self.local.wait_for(5, || self.state() == state),
            "expected {state:?}, the proxy is {:?}: {}",
            self.state(),
            self.local
                .tmux_out(&["capture-pane", "-p", "-t", &format!("={PROXY}:")])
                .trim()
        );
    }

    fn is_open(&self) -> bool {
        self.local
            .tmux(&["has-session", "-t", &format!("={PROXY}")])
            .status
            .success()
    }

    fn closes(&self) -> bool {
        self.local.wait_for(5, || !self.is_open())
    }

    fn view(&self) -> Viewer {
        let client = Command::new("tmux")
            .arg("-S")
            .arg(self.local.sock())
            .args(["-C", "attach-session", "-t", PROXY])
            .env_remove("TMUX")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        assert!(self.local.wait_for(5, || {
            self.local
                .tmux_out(&["list-clients", "-F", "#{client_session}"])
                .contains(PROXY)
        }));
        Viewer(client)
    }

    fn press_r(&self) {
        self.local
            .tmux_out(&["send-keys", "-t", &format!("={PROXY}:"), "r"]);
    }
}

impl Drop for Proxied {
    fn drop(&mut self) {
        self.local.end_background_programs();
    }
}

struct Viewer(Child);

impl Viewer {
    fn leave(mut self) {
        drop(self.0.stdin.take());
        self.0.wait().unwrap();
    }
}

#[test]
fn proxy_closes_when_the_agents_program_exits_by_itself() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    let pane = pane_id_of(&proxied.remote, "worker");
    let process = proxied
        .remote
        .tmux_out(&["display-message", "-p", "-t", &pane, "#{pane_pid}"]);
    Command::new("kill").arg(process.trim()).status().unwrap();
    assert!(proxied.closes());
}

#[test]
fn proxy_recovered_after_a_respawn_stays_open() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    let viewer = proxied.view();
    proxied.end_agent_under_viewer();
    proxied.remote.ok(&["respawn", "worker"]);
    proxied.press_r();
    proxied.wait_for_state("connected");
    viewer.leave();
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert!(proxied.is_open());
}

#[test]
fn reconnecting_never_reaches_another_agent_that_took_the_name() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    let viewer = proxied.view();
    proxied.end_agent_under_viewer();
    proxied.remote.create_fake("worker");
    proxied.press_r();
    proxied.wait_for_state("disconnected");
    viewer.leave();
    assert!(proxied.closes());
}

#[test]
fn proxy_of_a_renamed_agent_reconnects() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    proxied.remote.ok(&["rename", "worker", "renamed"]);
    proxied
        .remote
        .tmux_out(&["detach-client", "-s", "=renamed"]);
    proxied.wait_for_state("ended");
    proxied.press_r();
    proxied.wait_for_state("connected");
}

#[test]
fn explicit_stop_closes_the_proxy_under_its_viewer() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    let _viewer = proxied.view();
    let stopped = proxied.tx_remote(&["stop", "rbox:worker"]);
    assert!(stopped.status.success(), "{stopped:?}");
    assert!(!proxied.is_open());
}

#[test]
fn stopping_an_agent_that_already_ended_closes_its_proxy_and_says_so() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    let _viewer = proxied.view();
    proxied.end_agent_under_viewer();
    let stopped = proxied.tx_remote(&["stop", "rbox:worker"]);
    assert!(stopped.status.success(), "{stopped:?}");
    assert!(
        String::from_utf8_lossy(&stopped.stdout).ends_with("\tended\n"),
        "{stopped:?}"
    );
    assert!(!proxied.is_open());
}

#[test]
fn failed_stop_leaves_the_proxy_open() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    let stopped = proxied.tx_remote(&["stop", "rbox:nobody"]);
    assert!(!stopped.status.success(), "{stopped:?}");
    assert!(proxied.is_open());
}
