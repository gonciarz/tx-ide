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
        self.option_of(PROXY, option)
    }

    fn option_of(&self, session: &str, option: &str) -> String {
        let shown = self
            .local
            .tmux(&["show-options", "-vqt", &format!("={session}:"), option]);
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
        self.wait_for_state_of(PROXY, state);
    }

    fn wait_for_state_of(&self, session: &str, state: &str) {
        let current = || self.option_of(session, "@tx-remote-state");
        assert!(
            self.local.wait_for(5, || current() == state),
            "expected {state:?}, {session} is {:?}: {}",
            current(),
            self.local
                .tmux_out(&["capture-pane", "-p", "-t", &format!("={session}:")])
                .trim()
        );
    }

    fn is_open(&self) -> bool {
        self.has_session(PROXY)
    }

    fn has_session(&self, session: &str) -> bool {
        self.local
            .tmux(&["has-session", "-t", &format!("={session}")])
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

    /// Ends the proxy's ssh session as a lost connection does.
    fn lose_connection(&self) {
        let client = self
            .remote
            .tmux_out(&["list-clients", "-F", "#{client_pid}"]);
        Command::new("kill").args(["-KILL", &client]).status().unwrap();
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
fn a_name_taken_after_a_rename_opens_the_new_agent_and_the_renamed_one_keeps_its_proxy() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    let renamed_id = proxied.option("@tx-remote-agent-id");
    proxied.remote.ok(&["rename", "worker", "renamed"]);
    let new_id = proxied.remote.create_fake("worker").trim().to_owned();

    let opened = proxied.tx_remote(&["open", "rbox:worker", "--detach"]);
    assert!(opened.status.success(), "{opened:?}");

    assert_eq!(proxied.option("@tx-remote-agent-id"), new_id);
    proxied.wait_for_state("connected");
    assert_eq!(
        proxied.option_of("renamed@rbox", "@tx-remote-agent-id"),
        renamed_id
    );
    for option in ["@tx-name", "@tx-view-bound"] {
        assert_eq!(proxied.option_of("renamed@rbox", option), "rbox:renamed");
    }
    // The renamed agent's proxy now reports on its own session, not on the one with its old name.
    proxied
        .remote
        .tmux_out(&["detach-client", "-s", "=renamed"]);
    proxied.wait_for_state_of("renamed@rbox", "ended");
    assert_eq!(proxied.state(), "connected");
}

#[test]
fn a_name_taken_after_an_agent_ended_opens_the_new_agent_and_leaves_the_viewer_its_proxy() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    let ended_id = proxied.option("@tx-remote-agent-id");
    let viewer = proxied.view();
    proxied.end_agent_under_viewer();
    let new_id = proxied.remote.create_fake("worker").trim().to_owned();

    let opened = proxied.tx_remote(&["open", "rbox:worker", "--detach"]);
    assert!(opened.status.success(), "{opened:?}");

    assert_eq!(proxied.option("@tx-remote-agent-id"), new_id);
    proxied.wait_for_state("connected");
    let ended_proxy = format!("{ended_id}@rbox");
    assert!(proxied.has_session(&ended_proxy));
    viewer.leave();
    assert!(
        proxied
            .local
            .wait_for(5, || !proxied.has_session(&ended_proxy))
    );
    assert!(proxied.is_open());
}

#[test]
fn a_renamed_agents_proxy_follows_it_when_opened_by_the_new_name() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    let id = proxied.option("@tx-remote-agent-id");
    proxied.remote.ok(&["rename", "worker", "renamed"]);

    let old_name = proxied.tx_remote(&["open", "rbox:worker", "--detach"]);
    assert!(!old_name.status.success(), "{old_name:?}");
    let new_name = proxied.tx_remote(&["open", "rbox:renamed", "--detach"]);
    assert!(new_name.status.success(), "{new_name:?}");

    assert!(!proxied.is_open());
    assert_eq!(proxied.option_of("renamed@rbox", "@tx-remote-agent-id"), id);
}

#[test]
fn an_open_proxy_is_still_shown_when_its_host_cant_be_asked() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    let programs = proxied.remote.state().join("programs");
    std::fs::rename(programs.join("remote-tx"), programs.join("reinstalling")).unwrap();

    let opened = proxied.tx_remote(&["open", "rbox:worker", "--detach"]);

    assert!(opened.status.success(), "{opened:?}");
    assert_eq!(
        String::from_utf8_lossy(&opened.stdout),
        format!("{PROXY}\n")
    );
    assert!(
        String::from_utf8_lossy(&opened.stderr).contains("could not check"),
        "{opened:?}"
    );
}

#[test]
fn agents_that_swapped_names_swap_their_proxies() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    let first_id = proxied.option("@tx-remote-agent-id");
    let second_id = proxied.remote.create_fake("other").trim().to_owned();
    let opened = proxied.tx_remote(&["open", "rbox:other", "--detach"]);
    assert!(opened.status.success(), "{opened:?}");
    for (from, to) in [("worker", "spare"), ("other", "worker"), ("spare", "other")] {
        proxied.remote.ok(&["rename", from, to]);
    }

    let opened = proxied.tx_remote(&["open", "rbox:worker", "--detach"]);
    assert!(opened.status.success(), "{opened:?}");

    for (name, id) in [("worker", second_id), ("other", first_id)] {
        let session = format!("{name}@rbox");
        assert_eq!(proxied.option_of(&session, "@tx-remote-agent-id"), id);
        assert_eq!(proxied.option_of(&session, "@tx-remote-agent"), name);
    }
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

#[test]
fn a_proxy_comes_back_by_itself_when_tx_was_missing_for_a_moment() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    let programs = proxied.remote.state().join("programs");
    let (present, taken_away) = (programs.join("remote-tx"), programs.join("reinstalling"));
    std::fs::rename(&present, &taken_away).unwrap();
    proxied.lose_connection();
    let unavailable = proxied.local.state().join("remotes/rbox/.unavailable");
    assert!(
        proxied.local.wait_for(10, || unavailable.exists()),
        "never tried without tx: {}",
        proxied.state()
    );

    std::fs::rename(&taken_away, &present).unwrap();
    proxied.wait_for_state("connected");
    assert!(!unavailable.exists());
}

/// The proxy passes on the bytes it reads, past the host's key bindings, so the scroll keys have to
/// be handled where the terminal is: Codex, Cursor and Antigravity quit on `C-d`.
#[test]
fn the_scroll_keys_stay_on_this_machine_for_an_inline_remote_agent() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let proxied = Proxied::open();
    // Not `ok`: on tmux 3.5 `update` exits 1 over the theme hooks, after it has bound the keys.
    proxied.local.run(&["update"], &[], "");
    assert!(
        proxied.local.wait_for(5, || proxied
            .local
            .tmux_out(&["list-keys", "-T", "root", "C-d"])
            .contains("C-d")),
        "the scroll keys were never bound"
    );
    let received = proxied.remote.dir.path().join("received");
    let script = format!("stty raw -echo; exec cat -u > '{}'", received.display());
    let pane = pane_id_of(&proxied.remote, "worker");
    proxied
        .remote
        .tmux_out(&["respawn-pane", "-k", "-t", &pane, &script]);
    assert!(proxied.remote.wait_for(5, || received.exists()));
    proxied.local.in_outer_pane(&format!(
        "TMUX= tmux -S {} attach -t ={PROXY}",
        proxied.local.sock().display()
    ));
    assert!(
        proxied.local.wait_for(10, || proxied.local.tmux_out(&[
            "list-clients",
            "-F",
            "#{client_session}"
        ]) == PROXY),
        "the terminal never attached"
    );

    for key in ["C-d", "C-u", "C-d", "x"] {
        let output = Command::new("tmux")
            .arg("-S")
            .arg(proxied.local.outer_sock())
            .args(["send-keys", "-t", "=outer:", key])
            .env_remove("TMUX")
            .output()
            .unwrap();
        assert!(output.status.success());
    }

    let read = || std::fs::read(&received).unwrap_or_default();
    proxied.local.wait_for(5, || read().ends_with(b"x"));
    assert_eq!(read(), b"x");
}
