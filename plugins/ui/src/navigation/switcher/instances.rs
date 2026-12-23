//! A tx instance is identified by its live tmux server, independent of the app name,
//! run directory, --socket override and the version that started it.
use std::collections::HashSet;
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use tx_client::theme::MARK;
use tx_client::views::ViewKind;
use wait_timeout::ChildExt;

pub(super) struct View {
    pub id: String,
    pub name: String,
    pub prefix: String,
    last_attached: u64,
}

pub(super) struct Instance {
    pub socket: String,
    pub server: u32,
    pub switch_key: String,
    pub mark: String,
    pub views: Vec<View>,
}

// A stopped server may still have its socket open. Drain output concurrently so a large
// session list cannot fill the pipe and stall the child.
fn output(command: &mut Command) -> Option<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take().unwrap();
    thread::scope(|scope| {
        let reader = scope.spawn(move || {
            let mut buffer = Vec::new();
            stdout.read_to_end(&mut buffer).map(|_| buffer)
        });
        let Ok(Some(status)) = child.wait_timeout(Duration::from_millis(350)) else {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        };
        status.success().then_some(())?;
        let bytes = reader.join().unwrap().ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    })
}

fn tmux(socket: &str, arguments: &[&str]) -> Option<String> {
    output(
        Command::new("tmux")
            .env_remove("TMUX")
            .args(["-N", "-S", socket])
            .args(arguments),
    )
}

const TX_FILTER: &str = "#{&&:#{@tx-bin},#{&&:#{@tx-data},#{@tx-arguments}}}";
const FORMAT: &str = "#{pid}\t#{?@tx-key-ui-views,#{@tx-key-ui-views},#{@tx-key-ide-views}}\t#{@tx-mark}\t#{prefix}\t#{session_id}\t#{session_last_attached}\t#{?@tx-id,0,#{@tx-view}}\t#{@tx-view-kind}\t#{session_name}";

impl Instance {
    pub fn read(socket: &str) -> Option<Self> {
        let listing = tmux(socket, &["list-sessions", "-f", TX_FILTER, "-F", FORMAT])?;
        let (server, rest) = listing.split_once('\t')?;
        let (switch_key, rest) = rest.split_once('\t')?;
        let (mark, _) = rest.split_once('\t')?;
        let mut views = Vec::new();
        for line in listing.lines() {
            let fields: Vec<_> = line.splitn(9, '\t').collect();
            let [_, _, _, prefix, id, last, "1", kind, name] = fields.as_slice() else {
                continue;
            };
            if !kind.parse::<ViewKind>().is_ok_and(ViewKind::is_attachable) {
                continue;
            };
            views.push(View {
                id: id.to_string(),
                name: name.to_string(),
                prefix: prefix.to_string(),
                last_attached: last.parse().unwrap_or(0),
            });
        }
        Some(Self {
            socket: socket.to_owned(),
            server: server.parse().ok()?,
            switch_key: switch_key.to_owned(),
            mark: mark.trim().to_owned(),
            views,
        })
    }

    // A server without a view has no destination. In particular, never fall back to
    // an agent simply because it was the last session attached.
    pub fn landing(&self) -> Option<&View> {
        self.views
            .iter()
            .rev()
            .max_by_key(|view| view.last_attached)
    }

    pub fn label(&self) -> &str {
        if !self.mark.is_empty() && self.mark != MARK {
            return &self.mark;
        }
        self.socket
            .strip_suffix("/tmux.sock")
            .unwrap_or(&self.socket)
    }
}

// lsof -F0 terminates fields with NUL and records with NL. Versions >= 4.94 omit the
// leading `f` field when not requested, so `n` fields can begin right after `\n`. On
// Linux, lsof also appends ` type=STREAM` to Unix stream socket names.
fn parse_lsof_sockets(listing: &str) -> Vec<&str> {
    listing
        .split(['\0', '\n'])
        .filter_map(|field| field.strip_prefix('n'))
        .map(|socket| socket.strip_suffix(" type=STREAM").unwrap_or(socket))
        .filter(|socket| socket.starts_with('/') && !socket.contains(char::is_control))
        .collect()
}

fn discover_sockets(user: u32) -> Vec<String> {
    let Some(listing) = output(Command::new("lsof").args([
        "-nP",
        "-a",
        "-u",
        &user.to_string(),
        "-c",
        "tmux",
        "-U",
        "-F0n",
    ])) else {
        return Vec::new();
    };
    parse_lsof_sockets(&listing)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

fn discover_from_candidates(local: Instance, candidates: Vec<String>, user: u32) -> Vec<Instance> {
    let mut seen = HashSet::from([local.server]);
    let mut instances = vec![local];
    let mut sockets = candidates
        .into_iter()
        .filter(|socket| socket != &instances[0].socket)
        .filter(|socket| {
            Path::new(socket)
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.file_type().is_socket() && metadata.uid() == user)
        })
        .collect::<Vec<_>>();
    sockets.sort_unstable();
    sockets.dedup();
    for batch in sockets.chunks(8) {
        thread::scope(|scope| {
            let probes: Vec<_> = batch
                .iter()
                .map(|socket| scope.spawn(|| Instance::read(socket)))
                .collect();
            for probe in probes {
                if let Some(instance) = probe.join().unwrap()
                    && seen.insert(instance.server)
                {
                    instances.push(instance);
                }
            }
        });
    }
    instances
}

pub(super) fn discover(local: Instance) -> Vec<Instance> {
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    let candidates = discover_sockets(user);
    discover_from_candidates(local, candidates, user)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn instance(socket: &str, mark: &str) -> Instance {
        Instance {
            socket: socket.to_owned(),
            server: 1,
            switch_key: "s".to_owned(),
            mark: mark.to_owned(),
            views: Vec::new(),
        }
    }

    struct ScratchServer {
        socket: PathBuf,
    }

    impl ScratchServer {
        fn start(socket: PathBuf, session: &str) -> Self {
            if let Some(parent) = socket.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            let status = Command::new("tmux")
                .env_remove("TMUX")
                .args(["-f", "/dev/null", "-S"])
                .arg(&socket)
                .args(["new-session", "-d", "-s", session, "sleep 60"])
                .status()
                .unwrap();
            assert!(status.success(), "failed to start scratch tmux server");
            Self { socket }
        }

        fn set_option(&self, arguments: &[&str]) {
            let status = Command::new("tmux")
                .env_remove("TMUX")
                .args(["-N", "-S"])
                .arg(&self.socket)
                .arg("set-option")
                .args(arguments)
                .status()
                .unwrap();
            assert!(status.success(), "tmux set-option {arguments:?} failed");
        }

        fn socket_str(&self) -> String {
            self.socket.to_string_lossy().into_owned()
        }
    }

    impl Drop for ScratchServer {
        fn drop(&mut self) {
            let _ = Command::new("tmux")
                .env_remove("TMUX")
                .args(["-N", "-S"])
                .arg(&self.socket)
                .arg("kill-server")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    #[test]
    fn label_prefers_custom_mark_and_falls_back_to_socket_dir() {
        assert_eq!(
            instance("/tmp/timeline-ui.u/tmux.sock", "dev:timeline-ui").label(),
            "dev:timeline-ui"
        );
        assert_eq!(
            instance("/tmp/tx-ide.u/tmux.sock", MARK).label(),
            "/tmp/tx-ide.u"
        );
        assert_eq!(
            instance("/tmp/tx-ide.u/tmux.sock", "").label(),
            "/tmp/tx-ide.u"
        );
    }

    #[test]
    fn parse_lsof_sockets_handles_macos_linux_and_shim_formats() {
        let macos = "p100\0\nf7\0n/tmp/macos.u/tmux.sock\0\n";
        assert_eq!(parse_lsof_sockets(macos), vec!["/tmp/macos.u/tmux.sock"]);

        let linux = concat!(
            "p200\0\n",
            "n/tmp/linux-a.u/tmux.sock type=STREAM\0\n",
            "n/tmp/linux-a.u/tmux.sock type=STREAM\0\n",
            "p201\0\n",
            "ntype=STREAM\0\n",
            "p202\0\n",
            "n/tmp/linux-b.u/tmux.sock type=STREAM\0\n",
        );
        assert_eq!(
            parse_lsof_sockets(linux),
            vec![
                "/tmp/linux-a.u/tmux.sock",
                "/tmp/linux-a.u/tmux.sock",
                "/tmp/linux-b.u/tmux.sock",
            ]
        );

        let shim = "n/tmp/one/tmux.sock\0n/tmp/two/tmux.sock\0";
        assert_eq!(
            parse_lsof_sockets(shim),
            vec!["/tmp/one/tmux.sock", "/tmp/two/tmux.sock"]
        );

        let filtered = concat!(
            "p300\0\n",
            "n./relative.sock type=STREAM\0\n",
            "n@/tmp/abstract type=STREAM\0\n",
            "n/tmp/bad\rpath type=STREAM\0\n",
            "n/tmp/valid.sock type=STREAM\0\n",
        );
        assert_eq!(parse_lsof_sockets(filtered), vec!["/tmp/valid.sock"]);
    }

    #[test]
    fn discover_finds_sibling_scratch_tx_server_without_probing_outside_servers() {
        tx_tests::require_tmux!();
        let lsof_available = Command::new("lsof")
            .arg("-v")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();
        if !lsof_available {
            return;
        }

        let directory = tempfile::Builder::new()
            .prefix("tx-sw-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = directory.path().canonicalize().unwrap();
        let local_server = ScratchServer::start(root.join("a/tmux.sock"), "home");
        let sibling_server = ScratchServer::start(root.join("b/tmux.sock"), "work");
        let plain_server = ScratchServer::start(root.join("c/tmux.sock"), "plain");

        for (server, session, mark) in [
            (&local_server, "home", "dev:local"),
            (&sibling_server, "work", "dev:sibling"),
        ] {
            server.set_option(&["-g", "@tx-bin", "/usr/bin/true"]);
            server.set_option(&["-g", "@tx-data", "/tmp/tx-data"]);
            server.set_option(&["-g", "@tx-arguments", "--app test"]);
            server.set_option(&["-g", "@tx-key-ui-views", "s"]);
            server.set_option(&["-g", "@tx-mark", mark]);
            server.set_option(&["-t", session, "@tx-view", "1"]);
            server.set_option(&["-t", session, "@tx-view-kind", "home"]);
        }

        // SAFETY: geteuid has no preconditions.
        let user = unsafe { libc::geteuid() };
        let local = Instance::read(&local_server.socket_str()).expect("read local scratch server");
        let root_prefix = format!("{}/", root.display());

        // Real lsof discovery, scoped strictly to this test's scratch directory before any
        // tmux probe runs so unrelated live servers are never touched.
        let scoped_candidates: Vec<String> = discover_sockets(user)
            .into_iter()
            .filter(|socket| socket.starts_with(&root_prefix))
            .collect();
        assert!(
            scoped_candidates
                .iter()
                .any(|socket| socket == &sibling_server.socket_str()),
            "lsof did not discover sibling scratch socket; got {scoped_candidates:?}"
        );
        assert!(
            scoped_candidates
                .iter()
                .any(|socket| socket == &plain_server.socket_str()),
            "lsof did not discover plain scratch socket; got {scoped_candidates:?}"
        );

        let discovered = discover_from_candidates(local, scoped_candidates, user);
        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].socket, local_server.socket_str());
        assert_eq!(discovered[1].socket, sibling_server.socket_str());
        assert_eq!(discovered[1].label(), "dev:sibling");
        assert_eq!(discovered[1].views.len(), 1);
        assert_eq!(discovered[1].views[0].name, "work");
    }
}
