//! A tx instance is identified by its live tmux server, independent of the app name,
//! run directory, --socket override and the version that started it.
use std::collections::HashSet;
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use wait_timeout::ChildExt;

#[derive(Clone)]
pub(super) struct Session {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub prefix: String,
    pub windows: String,
    pub attached: bool,
    last_attached: u64,
}

pub(super) struct Instance {
    pub socket: String,
    pub server: u32,
    pub switch_key: String,
    pub views: Vec<Session>,
    // A test IDE can be running before it has a view. Keep only its landing session.
    pub landing: Session,
}

// A stopped server may still have its socket open. Drain output concurrently so a large
// session list or pane capture cannot fill the pipe and stall the child.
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
const FORMAT: &str = "#{pid}\t#{@tx-key-ide-views}\t#{prefix}\t#{session_id}\t#{session_last_attached}\t#{session_windows}\t#{session_attached}\t#{@tx-view}\t#{@tx-view-kind}\t#{session_name}";

impl Instance {
    pub fn read(socket: &str) -> Option<Self> {
        let listing = tmux(socket, &["list-sessions", "-f", TX_FILTER, "-F", FORMAT])?;
        let (server, rest) = listing.split_once('\t')?;
        let (switch_key, _) = rest.split_once('\t')?;
        let mut views = Vec::new();
        let mut fallback = None::<Session>;
        for line in listing.lines() {
            let fields: Vec<_> = line.splitn(10, '\t').collect();
            let [
                _,
                _,
                prefix,
                id,
                last,
                windows,
                attached,
                marker,
                kind,
                name,
            ] = fields.as_slice()
            else {
                continue;
            };
            let session = Session {
                id: id.to_string(),
                name: name.to_string(),
                kind: kind.to_string(),
                prefix: prefix.to_string(),
                windows: windows.to_string(),
                attached: *attached != "0",
                last_attached: last.parse().unwrap_or(0),
            };
            if *marker == "1" && !kind.is_empty() {
                views.push(session);
            } else if fallback
                .as_ref()
                .is_none_or(|old| session.last_attached > old.last_attached)
            {
                fallback = Some(session);
            }
        }
        views.sort_by(|left, right| left.name.cmp(&right.name));
        let landing = views
            .iter()
            .rev()
            .max_by_key(|view| view.last_attached)
            .cloned()
            .or(fallback)?;
        Some(Self {
            socket: socket.to_owned(),
            server: server.parse().ok()?,
            switch_key: switch_key.to_owned(),
            views,
            landing,
        })
    }

    pub fn label(&self) -> &str {
        self.socket
            .strip_suffix("/tmux.sock")
            .unwrap_or(&self.socket)
    }

    pub fn preview(&self, session: &Session) -> Option<String> {
        tmux(
            &self.socket,
            &["capture-pane", "-p", "-t", &format!("{}:", session.id)],
        )
    }
}

pub(super) fn discover(local: Instance) -> Vec<Instance> {
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    let mut seen = HashSet::from([local.server]);
    let mut instances = vec![local];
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
        return instances;
    };
    let mut sockets = listing
        .split('\0')
        .filter_map(|field| field.strip_prefix('n'))
        .filter(|socket| socket.starts_with('/') && !socket.contains(char::is_control))
        .filter(|socket| *socket != instances[0].socket)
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
