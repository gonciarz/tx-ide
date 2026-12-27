//! A host that ssh reaches but where tx can't run. A stand-in `ssh` runs what it is given on a
//! stand-in host whose tx can be taken away and put back.

use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::time::{Duration, SystemTime};

use tx_tests::{Cli, shim_path_in};

/// The host's `tx`, with one running agent.
const HOST_TX: &str = r#"
agent='{"version": 2, "id": "id-1", "name": "worker", "engine": "claude", "working_directory": "/repo", "roles": [], "state": "idle", "created_at": 1.0, "last_modified_at": 1.0, "tags": []}'
case "$*" in
  *--ended*) echo '[]' ;;
  "ls --json") echo "[$agent]" ;;
  ls) printf 'id-1\tworker\n' ;;
  show*) echo "$agent" ;;
  "artifact path") echo "$HOME/store/plugins/artifacts" ;;
  _timeline-json*) echo '{}' ;;
esac"#;

/// A watcher that runs longer than this has not given up.
const GIVES_UP_WITHIN: u64 = 5;

struct Host {
    local: Cli,
    path: String,
    /// Names the control sockets, which are outside the sandbox.
    application: String,
}

impl Host {
    fn new() -> Self {
        let local = Cli::with_plugins(&["remote", "ui"]);
        local.write_yaml(
            "remotes:\n  rbox: rbox.example\n  rbox-typo: { ssh: rbox.example, appname: os-258 }\n",
        );
        // This stand-in turns into the host's shell, so a signal meant for ssh arrives there. The
        // login shell is bash, which replaces itself with its last command, so the signal reaches
        // the script. dash stays as the script's parent and would die without it.
        let path = local.shim_path(&[(
            "ssh",
            &format!(
                r#"case "$*" in *"-O check"*) exit 0 ;; esac
socket=$(printf '%s\n' "$@" | sed -n 's/^ControlPath=//p')
touch "$socket"
echo "$socket" >> '{home}/sessions'
[ -e '{home}/unreachable' ] && exit 255
while [ "$1" != "--" ]; do shift; done
shift 2
exec env -i HOME='{home}' TMPDIR='{home}' SHELL=/bin/bash PATH='{home}/bin:{home}/system' /bin/sh -c "$*""#,
                home = local.state().join("host").display()
            ),
        )]);
        let application = local.dir.path().file_name().unwrap().to_string_lossy().into_owned();
        let host = Self {
            local,
            path,
            application,
        };
        let store = host.home().join("store/plugins/artifacts");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(".log.jsonl"), "").unwrap();
        std::fs::write(host.home().join("store/log.jsonl"), "").unwrap();
        // The host has the system's programs but no tx of its own: one installed on this machine
        // would stand in for the host's. tx runs in the host's login shell, and a system profile
        // may set PATH afresh (Gentoo's does, from /etc/env.d), so the host's own profile sets it
        // again, as a user's does.
        system_without_tx(&host.home().join("system"));
        std::fs::write(
            host.home().join(".bash_profile"),
            "export PATH=\"$HOME/bin:$HOME/system\"\n",
        )
        .unwrap();
        host.install_tx();
        host
    }

    fn home(&self) -> PathBuf {
        self.local.state().join("host")
    }

    fn install_tx(&self) {
        shim_path_in(&self.home().join("bin"), &[("tx", HOST_TX)]);
    }

    /// Puts a tx on the host that does `script` whatever it is asked.
    fn replace_tx(&self, script: &str) {
        shim_path_in(&self.home().join("bin"), &[("tx", script)]);
    }

    fn remove_tx(&self) {
        std::fs::remove_file(self.home().join("bin/tx")).unwrap();
    }

    fn environment(&self) -> [(&str, &str); 2] {
        [("PATH", &self.path), ("TX_APPNAME", &self.application)]
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.local.run(arguments, &self.environment(), "")
    }

    /// What an open view does every few seconds.
    fn sync_in_background(&self) {
        self.run(&["_remote-sync"]);
    }

    fn start_watcher(&self, entry: &str) -> Child {
        self.local
            .command(&["_remote-artifact-watch", entry], &self.environment())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn cache_the_agent(&self) {
        assert!(self.run(&["_remote-sync", "--host", "rbox"]).status.success());
        assert!(self.cached_agents().contains("worker"));
    }

    /// Runs a watcher until its first sync is done, after ending the one that runs now: that one may
    /// have started before the host's tx was replaced.
    fn let_a_new_watcher_catch_up(&self) {
        self.run(&["remote", "disconnect", "rbox"]);
        let lock = self.remote_file("rbox", ".watch.lock");
        assert!(self.local.wait_for(10, || {
            std::fs::File::open(&lock).is_ok_and(|file| file.try_lock().is_ok())
        }));
        assert!(!self.is_watched());
        let mut watcher = self.start_watcher("rbox");
        let watched = self.becomes_watched();
        // SAFETY: the watcher is a child of this test that is not reaped yet.
        unsafe { libc::kill(watcher.id() as libc::pid_t, libc::SIGTERM) };
        watcher.wait().unwrap();
        assert!(watched);
    }

    /// The control socket of every ssh session so far.
    fn sessions(&self) -> Vec<String> {
        std::fs::read_to_string(self.home().join("sessions"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn remote_file(&self, entry: &str, file: &str) -> PathBuf {
        self.local.state().join("remotes").join(entry).join(file)
    }

    fn reason(&self, entry: &str) -> Option<String> {
        std::fs::read_to_string(self.remote_file(entry, ".unavailable")).ok()
    }

    fn is_watched(&self) -> bool {
        self.remote_file("rbox", ".watch.connected").exists()
    }

    fn becomes_watched(&self) -> bool {
        self.local.wait_for(10, || self.is_watched())
    }

    /// As if the last try had been a minute ago.
    fn let_a_minute_pass(&self) {
        std::fs::File::options()
            .write(true)
            .open(self.remote_file("rbox", ".unavailable"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
    }

    fn cached_agents(&self) -> String {
        std::fs::read_to_string(self.local.state().join("remotes/rbox.json")).unwrap_or_default()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.local.end_background_programs();
        for socket in self.sessions() {
            let _ = std::fs::remove_file(socket);
        }
    }
}

/// Fills `directory` with links to the programs of `/usr/bin` and `/bin`, all but `tx`.
fn system_without_tx(directory: &Path) {
    std::fs::create_dir_all(directory).unwrap();
    for system in ["/usr/bin", "/bin"] {
        let Ok(entries) = std::fs::read_dir(system) else {
            continue;
        };
        for entry in entries.flatten() {
            let link = directory.join(entry.file_name());
            // A name met twice (`/bin` linked to `usr/bin`) is linked once, dangling or not.
            if entry.file_name() != "tx" && link.symlink_metadata().is_err() {
                std::os::unix::fs::symlink(entry.path(), link).unwrap();
            }
        }
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn every_command_says_that_tx_is_missing_on_the_host() {
    tx_tests::require_tmux!();
    let host = Host::new();
    host.remove_tx();
    for arguments in [
        &["remote", "agents", "rbox"][..],
        &["remote", "artifacts", "rbox:worker"],
        &["remote", "create", "rbox:new", "--cwd", "/repo"],
        &["remote", "send", "rbox:worker", "--", "hello"],
        &["remote", "open", "rbox:worker", "--detach"],
        &["_remote-sync", "--host", "rbox"],
        &["_remote-artifact-fetch", "rbox", "art-1"],
    ] {
        let output = host.run(arguments);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {output:?}");
        let stderr = stderr(&output);
        assert!(
            stderr.contains("tx is not available there: ") && stderr.contains("not found"),
            "{arguments:?}: {stderr}"
        );
    }
}

#[test]
fn a_host_that_loses_its_tx_keeps_its_cached_agents() {
    tx_tests::require_tmux!();
    let host = Host::new();
    assert!(host.run(&["_remote-sync", "--host", "rbox"]).status.success());
    assert!(host.cached_agents().contains("worker"));

    host.remove_tx();
    host.run(&["_remote-sync", "--host", "rbox"]);

    assert!(host.cached_agents().contains("worker"));
}

const NO_AGENTS: &str = r#"case "$*" in *--json*) echo '[]' ;; esac"#;

#[test]
fn a_host_whose_tx_fails_keeps_its_cached_agents() {
    tx_tests::require_tmux!();
    for failing in ["echo broken >&2; exit 1", "kill -KILL $$"] {
        let host = Host::new();
        host.cache_the_agent();
        host.replace_tx(failing);

        assert!(!host.run(&["_remote-sync", "--host", "rbox"]).status.success(), "{failing}");
        assert!(host.cached_agents().contains("worker"), "{failing}: emptied by the sync");
        assert_eq!(host.reason("rbox"), None, "{failing}: tx is there, it only fails");

        host.let_a_new_watcher_catch_up();
        assert!(host.cached_agents().contains("worker"), "{failing}: emptied by the watcher");
    }
}

#[test]
fn a_host_without_agents_empties_its_cached_agents() {
    tx_tests::require_tmux!();
    let host = Host::new();
    host.cache_the_agent();
    host.replace_tx(NO_AGENTS);
    assert!(host.run(&["_remote-sync", "--host", "rbox"]).status.success());
    assert!(!host.cached_agents().contains("worker"), "kept by the sync");

    host.install_tx();
    host.cache_the_agent();
    host.replace_tx(NO_AGENTS);
    host.let_a_new_watcher_catch_up();
    assert!(!host.cached_agents().contains("worker"), "kept by the watcher");
}

#[test]
fn a_watcher_gives_up_where_tx_cannot_run_and_says_why() {
    tx_tests::require_tmux!();
    let host = Host::new();
    host.remove_tx();
    for (entry, reason) in [
        ("rbox", "not found"),
        ("rbox-typo", "no tx instance 'os-258' on this host"),
    ] {
        let mut watcher = host.start_watcher(entry);
        let gave_up = host
            .local
            .wait_for(GIVES_UP_WITHIN, || watcher.try_wait().unwrap().is_some());
        let _ = watcher.kill();
        let _ = watcher.wait();
        assert!(gave_up, "{entry}: still running");
        let recorded = host.reason(entry).unwrap_or_default();
        assert!(recorded.contains(reason), "{entry}: {recorded:?}");
        assert!(!host.remote_file(entry, ".watch.connected").exists());
    }
}

#[test]
fn a_watcher_keeps_trying_while_the_connection_is_lost() {
    tx_tests::require_tmux!();
    let host = Host::new();
    std::fs::write(host.home().join("unreachable"), "").unwrap();
    let mut watcher = host.start_watcher("rbox");
    assert!(host.local.wait_for(10, || host.sessions().len() >= 2));
    assert_eq!(host.reason("rbox"), None);

    std::fs::remove_file(host.home().join("unreachable")).unwrap();
    assert!(host.becomes_watched());
    // SAFETY: the watcher is a child of this test that is not reaped yet.
    unsafe { libc::kill(watcher.id() as libc::pid_t, libc::SIGTERM) };
    watcher.wait().unwrap();
}

#[test]
fn open_views_leave_a_host_without_tx_alone_until_a_minute_has_passed() {
    tx_tests::require_tmux!();
    let host = Host::new();
    host.remove_tx();
    assert!(!host.run(&["remote", "agents", "rbox"]).status.success());
    let tried = |host: &Host| {
        host.sessions()
            .iter()
            .filter(|socket| socket.ends_with("@rbox.sock"))
            .count()
    };
    let before = tried(&host);
    host.sync_in_background();
    host.sync_in_background();
    assert_eq!(tried(&host), before);

    host.let_a_minute_pass();
    host.sync_in_background();
    host.sync_in_background();
    assert_eq!(tried(&host), before + 1);
}

#[test]
fn a_host_comes_back_by_itself_after_tx_was_reinstalled() {
    tx_tests::require_tmux!();
    let host = Host::new();
    host.sync_in_background();
    assert!(host.becomes_watched());

    host.remove_tx();
    assert!(!host.run(&["remote", "agents", "rbox"]).status.success());
    assert!(host.reason("rbox").is_some());
    assert!(!host.is_watched());

    host.install_tx();
    host.let_a_minute_pass();
    assert!(host.local.wait_for(10, || {
        host.sync_in_background();
        host.is_watched()
    }));
    assert_eq!(host.reason("rbox"), None);
}

#[test]
fn using_a_host_brings_it_back_at_once() {
    tx_tests::require_tmux!();
    let host = Host::new();
    host.remove_tx();
    host.run(&["remote", "agents", "rbox"]);
    assert!(host.reason("rbox").is_some());

    std::fs::write(host.home().join("unreachable"), "").unwrap();
    for arguments in [
        &["remote", "agents", "rbox"][..],
        &["remote", "send", "rbox:worker", "--", "hello"],
    ] {
        assert!(!host.run(arguments).status.success());
        assert!(
            host.reason("rbox").is_some(),
            "{arguments:?}: a host that can't be reached says nothing about its tx"
        );
    }

    std::fs::remove_file(host.home().join("unreachable")).unwrap();
    host.install_tx();
    assert!(host.run(&["remote", "agents", "rbox"]).status.success());
    assert_eq!(host.reason("rbox"), None);
    assert!(host.becomes_watched());
}

#[test]
fn the_host_list_says_why_tx_is_not_available() {
    tx_tests::require_tmux!();
    let host = Host::new();
    host.remove_tx();
    for entry in ["rbox", "rbox-typo"] {
        assert!(!host.run(&["remote", "agents", entry]).status.success());
    }
    let sessions = host.sessions().len();
    let listing = String::from_utf8(host.run(&["remote", "ls"]).stdout).unwrap();
    let lines: Vec<&str> = listing.lines().collect();
    let everyday = "rbox\trbox.example\tenabled\tconnected\tremote:rbox\tunavailable=";
    let instance = "rbox-typo\trbox.example\tenabled\tconnected\tremote:rbox-typo\tappname=os-258\tunavailable=no tx instance 'os-258' on this host";
    assert!(lines[0].starts_with(everyday) && lines[0].ends_with("not found"), "{listing}");
    assert!(lines[1].starts_with(instance), "{listing}");
    assert_eq!(lines.len(), 2, "{listing}");
    assert_eq!(host.sessions().len(), sessions, "the list asks no host");

    host.install_tx();
    host.run(&["remote", "agents", "rbox"]);
    let listing = String::from_utf8(host.run(&["remote", "ls"]).stdout).unwrap();
    assert!(listing.starts_with("rbox\trbox.example\tenabled\tconnected\tremote:rbox\n"), "{listing}");
}
