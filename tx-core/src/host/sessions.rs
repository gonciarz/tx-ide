//! Session storage shared by the built-in process command and clients. Agent
//! sessions have their own records and lifecycle in TxCore. Keep the existing
//! tmux option names so programs already running remain visible after an update.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::time::{Duration, Instant};

use crate::tmux::{Tmux, TmuxError, exact, is_no_server, no_session_left, server_quit};
use crate::{AgentId, CoreError, TxCore};

pub use crate::tmux::VIEW_OPTION;
pub const KIND_OPTION: &str = "@tx-view-kind";
/// RPC socket passed to `nvim --listen` by [`open`], used by [`close`] to send `:qa!`.
pub const NVIM_SOCKET_OPTION: &str = "@tx-nvim-socket";
const PARENT_OPTION: &str = "@tx-view-parent";
/// What a session stands for: an artifact id, or `<host>:<agent>` on a remote proxy.
pub const BOUND_OPTION: &str = "@tx-view-bound";
const TAGS_OPTION: &str = "@tx-view-tags";
const CREATED_OPTION: &str = "@tx-view-created";
/// What core sets on an agent's session.
pub use crate::tmux::TX_ID_OPTION as CORE_ID_OPTION;
const NVIM_REMOTE_TIMEOUT: Duration = Duration::from_millis(300);
const NVIM_EXIT_WAIT: Duration = Duration::from_millis(200);
const NVIM_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Keep Unix domain socket paths below macOS's 104-byte `sun_path` limit.
const MAX_SOCKET_PATH_BYTES: usize = 96;

/// What [`list`] asks `list-sessions` for: one line per session, as [`parse_sessions`] reads it.
pub const LIST_FORMAT: &str = "#{session_name}\t#{?@tx-id,0,#{@tx-view}}\t#{@tx-view-kind}\t#{@tx-view-parent}\t#{@tx-view-bound}\t#{@tx-view-tags}\t#{@tx-view-created}\t#{session_path}";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    Home,
    /// A saved layout owns its panes and never installs a home screen over them.
    Layout,
    Editor,
    /// nvim showing a diff artifact in diffview.
    Diff,
    /// nvim showing a tour artifact's stops as diagnostics and a quickfix list.
    Tour,
    Shell,
    Timeline,
    /// The resident agent graph behind prefix+g.
    Graph,
    Tutor,
    Mockup,
    /// The resident GitHub issue board behind prefix+b.
    Board,
    /// Local tmux proxy rendering a remote host's agent session over stdio-over-SSH.
    Remote,
}

impl SessionKind {
    pub const ALL: [SessionKind; 12] = [
        SessionKind::Home,
        SessionKind::Layout,
        SessionKind::Editor,
        SessionKind::Diff,
        SessionKind::Tour,
        SessionKind::Shell,
        SessionKind::Timeline,
        SessionKind::Graph,
        SessionKind::Tutor,
        SessionKind::Mockup,
        SessionKind::Board,
        SessionKind::Remote,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            SessionKind::Home => "home",
            SessionKind::Layout => "layout",
            SessionKind::Editor => "editor",
            SessionKind::Diff => "diff",
            SessionKind::Tour => "tour",
            SessionKind::Shell => "shell",
            SessionKind::Timeline => "timeline",
            SessionKind::Graph => "graph",
            SessionKind::Tutor => "tutor",
            SessionKind::Mockup => "mockup",
            SessionKind::Board => "board",
            SessionKind::Remote => "remote",
        }
    }

    /// A view owns the terminal's layout. Other kinds represent processes the
    /// session picker can show inside that layout, including shells and editors.
    pub fn is_attachable(self) -> bool {
        matches!(
            self,
            SessionKind::Home | SessionKind::Layout | SessionKind::Tutor
        )
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "unknown session kind {0:?} (expected home, layout, editor, diff, tour, shell, timeline, graph, tutor, mockup, board or remote)"
)]
pub struct InvalidSessionKind(pub String);

impl FromStr for SessionKind {
    type Err = InvalidSessionKind;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        SessionKind::ALL
            .into_iter()
            .find(|kind| kind.as_str() == text)
            .ok_or_else(|| InvalidSessionKind(text.to_owned()))
    }
}

impl std::fmt::Display for SessionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A session without an agent record. The kind distinguishes a view from a process.
#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    /// The tmux session name; unique on the server, shared with agents' tmux names.
    pub name: String,
    pub kind: SessionKind,
    pub working_directory: PathBuf,
    pub tags: Vec<String>,
    /// Optional parent agent. Orphan cleanup applies only to processes.
    pub parent_id: Option<AgentId>,
    /// Owner-defined, e.g. an artifact id.
    pub bound: Option<String>,
    pub created_at: f64,
}

pub struct SessionRequest<'a> {
    pub name: &'a str,
    pub kind: SessionKind,
    pub program: &'a str,
    pub arguments: &'a [String],
    pub working_directory: &'a Path,
    pub tags: &'a [String],
    pub parent_id: Option<&'a AgentId>,
    pub bound: Option<&'a str>,
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("'{0}' is an agent's session. Use tx stop {0}.")]
    OwnedByCore(String),
    #[error("'{0}' is not a managed session")]
    NotAView(String),
    #[error("no session named '{0}'")]
    NotFound(String),
    #[error("'{0}' is a view. Use tx ui view close {0}.")]
    IsView(String),
    #[error("'{0}' is a process. Use tx process close {0}.")]
    IsProcess(String),
    #[error("a session named '{0}' already exists")]
    NameTaken(String),
    #[error(transparent)]
    Tmux(#[from] TmuxError),
    #[error(transparent)]
    Core(#[from] CoreError),
}

/// Default shell when the caller supplied no program.
pub fn default_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| "sh".to_owned())
}

/// Connection and program startup paths shared by the core CLI and plugin clients.
pub struct Server {
    tmux: Tmux,
    nvim_runtime: PathBuf,
    nvim_user_file: PathBuf,
}

impl Server {
    pub fn from_core(core: &TxCore) -> Self {
        let config = core.config();
        Self::new(
            Tmux::new(
                crate::core::TMUX_BINARY,
                core.socket_path(),
                config.tmux_conf_path(),
            )
            .withholding(&config.given),
            config.directories.data.join("nvim"),
            config.directories.config.join("nvim/tx.lua"),
        )
    }

    pub fn new(tmux: Tmux, nvim_runtime: PathBuf, nvim_user_file: PathBuf) -> Self {
        Self {
            tmux,
            nvim_runtime,
            nvim_user_file,
        }
    }

    fn has_session(&self, name: &str) -> bool {
        self.tmux
            .run(&["has-session".into(), "-t".into(), exact(name).into()])
            .is_ok()
    }
}

/// A client-managed target: the session must exist, carry no `@tx-id`, and be marked `@tx-view`.
fn guard(server: &Server, name: &str) -> Result<(), SessionError> {
    if !server.has_session(name) {
        return Err(SessionError::NotFound(name.to_owned()));
    }
    if server.tmux.session_option(name, CORE_ID_OPTION).is_some() {
        return Err(SessionError::OwnedByCore(name.to_owned()));
    }
    if server.tmux.session_option(name, VIEW_OPTION).as_deref() != Some("1") {
        return Err(SessionError::NotAView(name.to_owned()));
    }
    Ok(())
}

// The general kill/rename commands also work on older marked sessions with
// no kind. The two scoped close commands must have a positive classification.
fn managed_kind(server: &Server, name: &str) -> Result<SessionKind, SessionError> {
    guard(server, name)?;
    server
        .tmux
        .session_option(name, KIND_OPTION)
        .and_then(|kind| kind.parse().ok())
        .ok_or_else(|| SessionError::NotAView(name.to_owned()))
}

pub fn is_nvim(program: &str) -> bool {
    Path::new(program)
        .file_name()
        .is_some_and(|name| name == "nvim")
}

fn has_listen_argument(arguments: &[String]) -> bool {
    arguments
        .iter()
        .any(|argument| argument == "--listen" || argument.starts_with("--listen="))
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// RPC socket path for an nvim process under `runtime_dir`, falling back to a hashed filename when
/// `runtime_dir/nvim-<session_name>.sock` would approach the OS `sun_path` limit.
fn nvim_socket_path(runtime_dir: &Path, session_name: &str) -> PathBuf {
    let direct = runtime_dir.join(format!("nvim-{session_name}.sock"));
    if direct.as_os_str().len() <= MAX_SOCKET_PATH_BYTES {
        return direct;
    }
    let digest = fnv1a_64(session_name.as_bytes());
    let hashed = runtime_dir.join(format!("nvim-{digest:016x}.sock"));
    if hashed.as_os_str().len() <= MAX_SOCKET_PATH_BYTES {
        return hashed;
    }
    PathBuf::from(format!("/tmp/tx-nvim-{digest:016x}.sock"))
}

/// Neovim gets a listen socket and the same post-init startup as the harness preview.
fn program_arguments_with_socket(
    program: &str,
    arguments: &[String],
    nvim_runtime: &Path,
    nvim_user_file: &Path,
    nvim_socket: Option<&Path>,
) -> Vec<String> {
    let mut words = arguments.to_vec();
    if is_nvim(program) {
        if let Some(socket) = nvim_socket
            && !has_listen_argument(arguments)
        {
            words.push("--listen".to_owned());
            words.push(socket.to_string_lossy().into_owned());
        }
        words.push("-c".to_owned());
        words.push(crate::host::nvim::startup(nvim_runtime, nvim_user_file));
    }
    words
}

pub fn program_arguments(
    program: &str,
    arguments: &[String],
    nvim_runtime: &Path,
    nvim_user_file: &Path,
) -> Vec<String> {
    program_arguments_with_socket(program, arguments, nvim_runtime, nvim_user_file, None)
}

/// A directory for tmux's `-c`, which is format-expanded: a literal `#` must be doubled.
pub fn tmux_directory(path: &Path) -> String {
    path.to_string_lossy().replace('#', "##")
}

/// Start the program with its arguments as separate words, then set the session metadata.
pub fn open(server: &Server, request: &SessionRequest<'_>) -> Result<Session, SessionError> {
    if server.has_session(request.name) {
        return Err(SessionError::NameTaken(request.name.to_owned()));
    }
    let working_directory = tmux_directory(request.working_directory);
    let nvim_socket = if is_nvim(request.program) && !has_listen_argument(request.arguments) {
        let socket = nvim_socket_path(
            server
                .tmux
                .socket()
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(Path::new("/tmp")),
            request.name,
        );
        if let Some(parent) = socket.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(&socket);
        Some(socket)
    } else {
        None
    };
    let arguments = program_arguments_with_socket(
        request.program,
        request.arguments,
        &server.nvim_runtime,
        &server.nvim_user_file,
        nvim_socket.as_deref(),
    );
    server.tmux.new_session(
        request.name,
        Path::new(&working_directory),
        request.program,
        &arguments,
        &[],
    )?;
    let created_at = crate::events::now();
    let tags = request.tags.join(",");
    let mut options = vec![
        (VIEW_OPTION, "1".to_owned()),
        (KIND_OPTION, request.kind.as_str().to_owned()),
        (CREATED_OPTION, created_at.to_string()),
    ];
    if let Some(socket) = &nvim_socket {
        options.push((NVIM_SOCKET_OPTION, socket.to_string_lossy().into_owned()));
    }
    if let Some(parent) = request.parent_id {
        options.push((PARENT_OPTION, parent.to_string()));
    }
    if let Some(bound) = request.bound {
        options.push((BOUND_OPTION, bound.to_owned()));
    }
    if !tags.is_empty() {
        options.push((TAGS_OPTION, tags));
    }
    for (option, value) in &options {
        server.tmux.run(&[
            "set-option".into(),
            "-t".into(),
            format!("={}:", request.name).into(),
            (*option).into(),
            crate::tmux::escape_trailing_semicolon(value).into(),
        ])?;
    }
    Ok(Session {
        name: request.name.to_owned(),
        kind: request.kind,
        working_directory: request.working_directory.to_path_buf(),
        tags: request.tags.to_vec(),
        parent_id: request.parent_id.cloned(),
        bound: request.bound.map(str::to_owned),
        created_at,
    })
}

/// Every managed session with a recognized kind, in tmux's listing order; none when no server
/// runs yet (`open` starts it).
pub fn list(server: &Server) -> Result<Vec<Session>, SessionError> {
    match server
        .tmux
        .run(&["list-sessions".into(), "-F".into(), LIST_FORMAT.into()])
    {
        Ok(listing) => Ok(parse_sessions(&listing)),
        Err(TmuxError::Failed { stderr, .. }) if is_no_server(&stderr) || server_quit(&stderr) => {
            Ok(Vec::new())
        }
        Err(error) => Err(error.into()),
    }
}

pub fn get(server: &Server, name: &str) -> Result<Option<Session>, SessionError> {
    Ok(list(server)?
        .into_iter()
        .find(|session| session.name == name))
}

/// Tmux socket, session id, and first pane id of a live managed session (view or process),
/// matching `tx where`'s format for core agents.
pub fn location(
    server: &Server,
    name: &str,
) -> Result<Option<crate::ExecutionLocation>, SessionError> {
    if get(server, name)?.is_none() {
        return Ok(None);
    }
    let output = match server.tmux.run(&[
        "list-panes".into(),
        "-t".into(),
        format!("{}:", exact(name)).into(),
        "-F".into(),
        "#{session_id}\t#{pane_id}".into(),
    ]) {
        Ok(output) => output,
        Err(TmuxError::Failed { stderr, .. })
            if is_no_server(&stderr) || server_quit(&stderr) || no_session_left(&stderr) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    let Some((session_target, pane_target)) =
        output.lines().next().and_then(|line| line.split_once('\t'))
    else {
        return Ok(None);
    };
    Ok(Some(crate::ExecutionLocation {
        socket: server.tmux.socket().to_owned(),
        session_target: session_target.to_owned(),
        pane_target: pane_target.to_owned(),
    }))
}

/// Close a managed session while protecting core agent records.
/// For editors opened with [`NVIM_SOCKET_OPTION`], asks Neovim to `:qa!` cleanly over its
/// RPC socket before killing the tmux session so its `--embed` backend is never orphaned at
/// `PPID=1`.
pub fn close(server: &Server, name: &str) -> Result<(), SessionError> {
    guard(server, name)?;
    close_managed(server, name)
}

pub fn close_process(server: &Server, name: &str) -> Result<(), SessionError> {
    if managed_kind(server, name)?.is_attachable() {
        return Err(SessionError::IsView(name.to_owned()));
    }
    close_managed(server, name)
}

pub fn close_view(server: &Server, name: &str) -> Result<(), SessionError> {
    if !managed_kind(server, name)?.is_attachable() {
        return Err(SessionError::IsProcess(name.to_owned()));
    }
    close_managed(server, name)
}

fn close_managed(server: &Server, name: &str) -> Result<(), SessionError> {
    let nvim_socket = server.tmux.session_option(name, NVIM_SOCKET_OPTION);
    if let Some(socket) = &nvim_socket {
        shutdown_nvim(socket, || !server.has_session(name));
    }
    server.tmux.kill_session(&exact(name))?;
    if let Some(socket) = nvim_socket {
        let _ = std::fs::remove_file(socket);
    }
    Ok(())
}

/// Run a noninteractive Neovim request without letting a stalled init or socket
/// block the caller. A failed request leaves the caller to use its fallback.
pub fn run_nvim_quietly(command: &mut Command, timeout: Duration) -> bool {
    let Ok(mut child) = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(NVIM_POLL_INTERVAL),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Best-effort clean shutdown of a Neovim process via its `--listen` socket so its `--embed` server
/// exits cleanly instead of surviving as a `PPID=1` orphan after `tmux kill-session`.
fn shutdown_nvim(socket: &str, session_gone: impl Fn() -> bool) {
    let socket_path = Path::new(socket);
    if socket_path.exists()
        && run_nvim_quietly(
            Command::new("nvim").args(["--server", socket, "--remote-send", "<C-\\><C-n>:qa!<CR>"]),
            NVIM_REMOTE_TIMEOUT,
        )
    {
        let exit_deadline = Instant::now() + NVIM_EXIT_WAIT;
        while Instant::now() < exit_deadline && socket_path.exists() && !session_gone() {
            std::thread::sleep(NVIM_POLL_INTERVAL);
        }
    }
    let _ = std::fs::remove_file(socket_path);
}

/// `rename-session`, under the same guard as `close`.
pub fn rename(server: &Server, name: &str, new_name: &str) -> Result<(), SessionError> {
    guard(server, name)?;
    if server.has_session(new_name) {
        return Err(SessionError::NameTaken(new_name.to_owned()));
    }
    server.tmux.rename_session(&exact(name), new_name)?;
    Ok(())
}

/// Closes processes whose parent agent is gone, forgotten by core or no longer running
/// (checked against tmux through `refresh_agent`). Returns the closed names.
pub fn close_orphans(server: &Server, core: &TxCore) -> Result<Vec<String>, SessionError> {
    close_orphans_among(server, core, list(server)?)
}

/// [`close_orphans`] for the sessions of a listing the caller already has.
pub fn close_orphans_among(
    server: &Server,
    core: &TxCore,
    sessions: impl IntoIterator<Item = Session>,
) -> Result<Vec<String>, SessionError> {
    let mut closed = Vec::new();
    for process in sessions
        .into_iter()
        .filter(|process| !process.kind.is_attachable())
    {
        let Some(parent) = &process.parent_id else {
            continue;
        };
        let orphaned = match core.refresh_agent(parent) {
            Ok(refreshed) => refreshed.agent().state == crate::LlmEngineState::Ended,
            Err(CoreError::NotFound(_)) => true,
            Err(error) => return Err(error.into()),
        };
        if orphaned {
            close(server, &process.name)?;
            closed.push(process.name);
        }
    }
    Ok(closed)
}

/// One `LIST_FORMAT` line per session; a session without `@tx-view 1` or without a known kind
/// is skipped.
pub fn parse_sessions(listing: &str) -> Vec<Session> {
    listing
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            let [name, marker, kind, parent, bound, tags, created, path] = fields.as_slice() else {
                return None;
            };
            if *marker != "1" {
                return None;
            }
            Some(Session {
                name: (*name).to_owned(),
                kind: kind.parse().ok()?,
                working_directory: PathBuf::from(path),
                tags: tags
                    .split(',')
                    .filter(|tag| !tag.is_empty())
                    .map(str::to_owned)
                    .collect(),
                parent_id: (!parent.is_empty()).then(|| parent.parse().ok()).flatten(),
                bound: (!bound.is_empty()).then(|| (*bound).to_owned()),
                created_at: created.parse().unwrap_or_default(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The session can end between the listing and `list-panes`; a server holding no other one
    /// then answers `no current target` until it quits.
    #[test]
    fn the_last_session_ending_under_location_leaves_none() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("tmux");
        std::fs::write(
            &fake,
            "#!/bin/sh\n\
             case \"$*\" in\n\
             *list-sessions*) printf 'view\\t1\\teditor\\t\\t\\t\\t0\\t/\\n' ;;\n\
             *) echo 'no current target' >&2; exit 1 ;;\n\
             esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tmux = Tmux::new(&fake, dir.path().join("s"), dir.path().join("c"));
        let server = Server::new(tmux, dir.path().into(), dir.path().join("tx.lua"));
        assert!(get(&server, "view").unwrap().is_some());
        assert!(location(&server, "view").unwrap().is_none());
    }

    #[test]
    fn nvim_views_get_the_runtime_after_their_own_arguments() {
        let arguments = ["/a/plan.md".to_owned()];
        let runtime = Path::new("/d/tx ide/nvim");
        let user_file = Path::new("/c/it's mine/nvim/tx.lua");
        let startup = crate::host::nvim::startup(runtime, user_file);
        assert!(startup.contains("/d/tx ide/nvim"));
        assert!(startup.contains("/c/it's mine/nvim/tx.lua"));
        let expected = ["/a/plan.md", "-c", &startup];
        assert_eq!(
            program_arguments("nvim", &arguments, runtime, user_file),
            expected
        );
        assert_eq!(
            program_arguments("/opt/homebrew/bin/nvim", &arguments, runtime, user_file),
            expected
        );
        for program in ["sh", "fake-nvim", "nvim-qt", "vim"] {
            assert_eq!(
                program_arguments(program, &arguments, runtime, user_file),
                arguments,
                "{program}"
            );
        }
        let socket = Path::new("/run/nvim-doc.sock");
        let with_socket =
            program_arguments_with_socket("nvim", &arguments, runtime, user_file, Some(socket));
        assert_eq!(
            with_socket,
            [
                "/a/plan.md",
                "--listen",
                "/run/nvim-doc.sock",
                "-c",
                &startup,
            ]
        );
        // Caller-provided --listen is respected without adding a second one.
        let explicit = ["--listen".to_owned(), "/custom.sock".to_owned()];
        let kept =
            program_arguments_with_socket("nvim", &explicit, runtime, user_file, Some(socket));
        assert_eq!(kept.iter().filter(|arg| *arg == "--listen").count(), 1);
    }

    #[test]
    fn nvim_socket_path_stays_within_unix_limit() {
        let short = nvim_socket_path(Path::new("/tmp/tx-run"), "plan-md");
        assert_eq!(short, PathBuf::from("/tmp/tx-run/nvim-plan-md.sock"));
        let long_name = "v".repeat(64);
        let long_dir = PathBuf::from("/Users/someone/.local/state/tx-ide/run");
        let bounded = nvim_socket_path(&long_dir, &long_name);
        assert!(
            bounded.as_os_str().len() <= MAX_SOCKET_PATH_BYTES,
            "{bounded:?} ({})",
            bounded.as_os_str().len()
        );
    }
}
