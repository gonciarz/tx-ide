//! Which tx instance on the host a `remotes:` entry reaches. A stand-in `ssh` runs what it is
//! given as sshd would: in a clean environment, through a login shell whose profile exports the
//! variables of the host's everyday instance.

use std::path::PathBuf;
use std::process::{Command, Output};

use tx_tests::{Cli, shim_path_in};

const APPNAME: &str = "os-285";

/// The host's `tx`: logs the instance it was run for, with the instance variables that leaked in,
/// and answers for one agent named after that instance.
const HOST_TX: &str = r#"
leaked=$(env | grep '^TX_' | grep -v '^TX_APPNAME=' | tr '\n' ' ')
echo "$TX_APPNAME|$leaked|tx $*" >> "$HOME/log"
agent='{"version": 2, "id": "id-'$TX_APPNAME'", "name": "worker-'$TX_APPNAME'", "engine": "claude", "working_directory": "/repo", "roles": [], "state": "idle", "created_at": 1.0, "last_modified_at": 1.0, "tags": []}'
store="$HOME/store-$TX_APPNAME/plugins/artifacts"
case "$*" in
  *--ended*) echo '[]' ;;
  "ls --json") echo "[$agent]" ;;
  ls) printf 'id-%s\tworker\n' "$TX_APPNAME" ;;
  show*) echo "$agent" ;;
  where*) printf '/host/tmux.sock\t$1\t%%1\n' ;;
  "artifact path") echo "$store" ;;
  "artifact path "*) echo "$store/art-1" ;;
  "artifact ls"*) printf 'ID\nart-1\n' ;;
  _timeline-json*) echo '{}' ;;
esac"#;

struct Host {
    local: Cli,
    path: String,
}

impl Host {
    fn new() -> Self {
        let local = Cli::with_plugins(&["remote", "ui"]);
        local.write_yaml(&format!(
            "remotes:\n  rbox: rbox.example\n  rbox-test: {{ ssh: rbox.example, appname: {APPNAME} }}\n  rbox-typo: {{ ssh: rbox.example, appname: os-258 }}\n",
        ));
        let home = local.state().join("host");
        for appname in ["everyday", APPNAME] {
            std::fs::create_dir_all(home.join(".local/share").join(appname).join("shipped"))
                .unwrap();
            let store = home.join(format!("store-{appname}/plugins/artifacts"));
            std::fs::create_dir_all(store.join("art-1")).unwrap();
            std::fs::write(store.join("art-1/current.md"), appname).unwrap();
            std::fs::write(
                store.join("art-1.json"),
                r#"{"id": "art-1", "filename": "a.md", "archived": false, "history": []}"#,
            )
            .unwrap();
        }
        let programs = home.join("bin");
        shim_path_in(
            &programs,
            &[
                ("tx", HOST_TX),
                (
                    "tmux",
                    r#"echo "$TX_APPNAME||tmux $*" >> "$HOME/log"; echo '%exit'"#,
                ),
            ],
        );
        std::fs::write(
            home.join(".profile"),
            format!(
                "PATH='{}':$PATH\nexport TX_APPNAME=everyday TX_ORIGIN_APPNAME=everyday TX_DATA_DIR=/everyday/data TX_RUN_DIR=/everyday/run TX_TMUX_SOCKET=/everyday/tmux.sock TX_CONFIG_FILE=/everyday/config.yaml\n",
                programs.display()
            ),
        )
        .unwrap();
        let path = local.shim_path(&[(
            "ssh",
            &format!(
                r#"case "$*" in *"-O check"*) exit 1 ;; esac
while [ "$1" != "--" ]; do shift; done
shift 2
printf '%s\n' "$*" >> '{home}/sessions'
exec env -i HOME='{home}' TMPDIR='{home}' USER=me SHELL=/bin/sh PATH="$PATH" /bin/sh -c "$*""#,
                home = home.display()
            ),
        )]);
        Self { local, path }
    }

    fn home(&self) -> PathBuf {
        self.local.state().join("host")
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.local.run(arguments, &[("PATH", &self.path)], "")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.home().join("log")).unwrap_or_default()
    }

    fn sessions(&self) -> String {
        std::fs::read_to_string(self.home().join("sessions")).unwrap_or_default()
    }

    fn cached_agents(&self, entry: &str) -> String {
        std::fs::read_to_string(self.local.state().join(format!("remotes/{entry}.json")))
            .unwrap_or_default()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // A watcher leads its own process group, which holds the script it left on the host.
        for entry in ["rbox", "rbox-test", "rbox-typo"] {
            let pid_file = self.local.state().join(format!("remotes/{entry}/.watch.pid"));
            if let Ok(pid) = std::fs::read_to_string(pid_file) {
                let _ = Command::new("kill")
                    .args(["-KILL", "--", &format!("-{}", pid.trim())])
                    .status();
            }
        }
        self.local.end_background_programs();
    }
}

#[test]
fn every_remote_command_runs_in_the_instance_its_entry_names() {
    tx_tests::require_tmux!();
    let host = Host::new();
    for (arguments, expected) in [
        (&["remote", "agents", "rbox-test"][..], "tx ls --json"),
        (&["remote", "agents", "rbox-test", "--ended"], "tx ls --ended --json"),
        (&["remote", "artifacts", "rbox-test:worker"], "tx artifact ls --session worker"),
        (&["remote", "create", "rbox-test:new", "--cwd", "/repo"], "tx create new --cwd /repo"),
        (&["remote", "send", "rbox-test:worker", "--", "it's me"], "tx send worker -- it's me"),
        (&["remote", "interrupt", "rbox-test:worker"], "tx interrupt worker"),
        (&["remote", "open", "rbox-test:worker", "--detach"], "tmux -S /host/tmux.sock -C"),
        (&["remote", "stop", "rbox-test:worker"], "tx stop id-os-285"),
        (&["_remote-sync", "--host", "rbox-test"], "tx _timeline-json"),
        (&["_remote-sync", "--host", "rbox-test", "--artifacts-only"], "tx ls --ended --json"),
        (&["_remote-artifact-fetch", "rbox-test", "art-1"], "tx artifact path art-1"),
    ] {
        let output = host.run(arguments);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        assert!(
            host.local.wait_for(5, || host.log().contains(expected)),
            "{arguments:?} never ran {expected:?}:\n{}",
            host.log()
        );
    }
    for watch_mode in ["watch_mode=0", "watch_mode=1"] {
        assert!(
            host.local.wait_for(5, || host.sessions().contains(watch_mode)),
            "no session with {watch_mode}"
        );
    }
    let strays: Vec<String> = host
        .log()
        .lines()
        .filter(|line| !line.starts_with(&format!("{APPNAME}||")))
        .map(str::to_owned)
        .collect();
    assert!(strays.is_empty(), "{strays:#?}");
}

#[test]
fn two_entries_on_one_host_keep_their_instances_apart() {
    tx_tests::require_tmux!();
    let host = Host::new();
    for entry in ["rbox", "rbox-test"] {
        let output = host.run(&["_remote-sync", "--host", entry]);
        assert!(output.status.success(), "{output:?}");
    }
    for (entry, own, other) in [
        ("rbox", "worker-everyday", "worker-os-285"),
        ("rbox-test", "worker-os-285", "worker-everyday"),
    ] {
        let cached = host.cached_agents(entry);
        assert!(cached.contains(own) && !cached.contains(other), "{entry}: {cached}");
        let artifact = host
            .local
            .state()
            .join(format!("remotes/{entry}/artifacts/art-1/current.md"));
        assert_eq!(
            std::fs::read_to_string(&artifact).unwrap(),
            own.trim_start_matches("worker-")
        );
    }
}

#[test]
fn an_instance_the_host_does_not_have_is_refused_and_not_created() {
    let host = Host::new();
    for arguments in [
        &["remote", "agents", "rbox-typo"][..],
        &["remote", "create", "rbox-typo:new", "--cwd", "/repo"],
        &["remote", "open", "rbox-typo:worker", "--detach"],
        &["_remote-sync", "--host", "rbox-typo"],
    ] {
        let output = host.run(arguments);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("no tx instance 'os-258' on this host"),
            "{arguments:?}: {stderr}"
        );
    }
    assert_eq!(host.log(), "");
    assert!(!host.home().join(".local/share/os-258").exists());
}

#[test]
fn the_host_list_shows_the_appname_of_an_entry_that_has_one() {
    let host = Host::new();
    let output = host.run(&["remote", "ls"]);
    let listing = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = listing.lines().collect();
    assert_eq!(lines[0], "rbox\trbox.example\tenabled\tidle\tremote:rbox");
    assert_eq!(
        lines[1],
        "rbox-test\trbox.example\tenabled\tidle\tremote:rbox-test\tappname=os-285"
    );
}
