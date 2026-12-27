//! The IDE’s view and pane helpers. Managed tmux sessions share the core host’s storage.
use crate::tmux::{Ui, UiError};
use std::path::Path;
use tx_core::TxCore;
use tx_core::host::sessions::{self, program_arguments, tmux_directory};

pub use tx_core::host::sessions::{
    BOUND_OPTION, CORE_ID_OPTION, InvalidSessionKind as InvalidViewKind, KIND_OPTION, LIST_FORMAT,
    NVIM_SOCKET_OPTION, Session as View, SessionError as ViewError, SessionKind as ViewKind,
    SessionRequest as ViewRequest, VIEW_OPTION, default_shell, is_nvim,
    parse_sessions as parse_views, run_nvim_quietly,
};

/// `1` on the home view's floor pane: the pane the home plugin keeps its TUI in.
pub const HOME_FLOOR_OPTION: &str = "@tx-home-floor";
/// Remote host short name (e.g. `studio`) on a [`ViewKind::Remote`] proxy session.
pub const REMOTE_HOST_OPTION: &str = "@tx-remote-host";
/// Remote agent name (e.g. `tx-assistant`) on a [`ViewKind::Remote`] proxy session.
pub const REMOTE_AGENT_OPTION: &str = "@tx-remote-agent";
/// The remote agent's id on a [`ViewKind::Remote`] proxy session: still its agent after a rename.
pub const REMOTE_AGENT_ID_OPTION: &str = "@tx-remote-agent-id";
/// Connection state (`connecting`, `connected`, `disconnected`, `ended`) on a remote proxy.
pub const REMOTE_STATE_OPTION: &str = "@tx-remote-state";
/// Display tag (e.g. `remote:studio`) on a remote proxy session.
pub const REMOTE_TAG_OPTION: &str = "@tx-remote-tag";
/// Controlling remote agent (`<host>:<agent>`) on a local view displaying a remote artifact.
pub const REMOTE_ARTIFACT_OWNER_OPTION: &str = "@tx-remote-artifact-owner";

/// The home screen and tutor offer a pane that the picker can replace.
/// Saved layouts keep their programs when a user selects another process.
pub(crate) fn hosts_nested_attaches(kind: ViewKind) -> bool {
    matches!(kind, ViewKind::Home | ViewKind::Tutor)
}

pub fn open(ui: &Ui, request: &ViewRequest<'_>) -> Result<View, ViewError> {
    sessions::open(&ui.server(), request)
}

pub fn list(ui: &Ui) -> Result<Vec<View>, ViewError> {
    sessions::list(&ui.server())
}

pub fn get(ui: &Ui, name: &str) -> Result<Option<View>, ViewError> {
    sessions::get(&ui.server(), name)
}

pub fn close(ui: &Ui, name: &str) -> Result<(), ViewError> {
    sessions::close(&ui.server(), name)
}

pub fn close_view(ui: &Ui, name: &str) -> Result<(), ViewError> {
    sessions::close_view(&ui.server(), name)
}

pub fn rename(ui: &Ui, name: &str, new_name: &str) -> Result<(), ViewError> {
    sessions::rename(&ui.server(), name, new_name)
}

pub fn close_orphans(ui: &Ui, core: &TxCore) -> Result<Vec<String>, ViewError> {
    sessions::close_orphans(&ui.server(), core)
}

pub fn close_orphans_among<'a>(
    ui: &Ui,
    core: &TxCore,
    views: impl IntoIterator<Item = &'a View>,
) -> Result<Vec<String>, ViewError> {
    sessions::close_orphans_among(&ui.server(), core, views.into_iter().cloned())
}

/// A session name from a title: every byte outside `[A-Za-z0-9_-]` becomes `-`, at most 64
/// bytes, `artifact` when nothing is left.
pub fn sanitize(title: &str) -> String {
    let name: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    if name.trim_matches('-').is_empty() {
        "artifact".to_owned()
    } else {
        name
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitDirection {
    /// Side by side (`split-window -h`).
    Horizontal,
    /// Stacked (`split-window -v`).
    Vertical,
}

pub struct SplitRequest<'a> {
    /// The pane to split: a tmux target such as `=view:.{top-right}` or a `%id`.
    pub target: &'a str,
    pub direction: SplitDirection,
    /// `-l`: lines or columns, or a percentage such as `50%`; tmux halves the pane when unset.
    pub size: Option<&'a str>,
    pub program: &'a str,
    pub arguments: &'a [String],
    pub working_directory: &'a Path,
}

/// The `split-window` argv for `request`, printing the new pane's id.
fn split_arguments(
    request: &SplitRequest<'_>,
    nvim_runtime: &Path,
    nvim_user_file: &Path,
) -> Vec<String> {
    let direction = match request.direction {
        SplitDirection::Horizontal => "-h",
        SplitDirection::Vertical => "-v",
    };
    let mut words = vec!["split-window".to_owned(), direction.to_owned()];
    if let Some(size) = request.size {
        words.extend(["-l".to_owned(), size.to_owned()]);
    }
    words.extend([
        "-t".to_owned(),
        request.target.to_owned(),
        "-c".to_owned(),
        tmux_directory(request.working_directory),
        "-P".to_owned(),
        "-F".to_owned(),
        "#{pane_id}".to_owned(),
        request.program.to_owned(),
    ]);
    words.extend(program_arguments(
        request.program,
        request.arguments,
        nvim_runtime,
        nvim_user_file,
    ));
    words
}

/// `split-window` running `program arguments…` beside or under `target`, the way `open` runs
/// a view's first pane: separate words, no shell, and an nvim pane gets tx-client's runtime.
/// Returns the new pane's id. A single word with spaces still goes through tmux's shell.
pub fn split(ui: &Ui, request: &SplitRequest<'_>) -> Result<String, UiError> {
    let words = split_arguments(request, ui.nvim_runtime(), ui.nvim_user_file());
    let arguments: Vec<&str> = words.iter().map(String::as_str).collect();
    Ok(ui.run(&arguments)?.trim().to_owned())
}

/// A pane of the home view, as [`home_panes`] lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomePane {
    pub id: String,
    /// It carries [`HOME_FLOOR_OPTION`].
    pub floor: bool,
    pub dead: bool,
    pub command: String,
}

/// Every pane of `session`, its first window's first pane first.
pub fn home_panes(ui: &Ui, session: &str) -> Result<Vec<HomePane>, UiError> {
    let format = format!(
        "#{{pane_id}}\t#{{{HOME_FLOOR_OPTION}}}\t#{{pane_dead}}\t#{{pane_current_command}}"
    );
    let listing = ui.run(&[
        "list-panes",
        "-s",
        "-t",
        &tx_core::tmux::exact(session),
        "-F",
        &format,
    ])?;
    Ok(parse_home_panes(&listing))
}

fn parse_home_panes(listing: &str) -> Vec<HomePane> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(4, '\t');
            Some(HomePane {
                id: fields.next()?.to_owned(),
                floor: fields.next()? == "1",
                dead: fields.next()? == "1",
                command: fields.next()?.to_owned(),
            })
        })
        .collect()
}

/// A pane of a session's current window, with its rectangle in cells, as [`window_panes`]
/// lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowPane {
    pub id: String,
    pub left: usize,
    pub top: usize,
    pub width: usize,
    pub height: usize,
    /// The program in the foreground, without its arguments (`#{pane_current_command}`).
    pub command: String,
}

/// Every pane of `session`'s current window, in tmux's pane-index order.
pub fn window_panes(ui: &Ui, session: &str) -> Result<Vec<WindowPane>, UiError> {
    let listing = ui.run(&[
        "list-panes",
        "-t",
        &format!("={session}:"),
        "-F",
        "#{pane_id}\t#{pane_left}\t#{pane_top}\t#{pane_width}\t#{pane_height}\t#{pane_current_command}",
    ])?;
    Ok(parse_window_panes(&listing))
}

fn parse_window_panes(listing: &str) -> Vec<WindowPane> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(6, '\t');
            Some(WindowPane {
                id: fields.next()?.to_owned(),
                left: fields.next()?.parse().ok()?,
                top: fields.next()?.parse().ok()?,
                width: fields.next()?.parse().ok()?,
                height: fields.next()?.parse().ok()?,
                command: fields.next()?.to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    use tx_core::AgentId;

    #[test]
    fn home_panes_are_parsed_in_order_with_their_mark() {
        assert_eq!(
            parse_home_panes("%0\t\t0\tzsh\n%4\t1\t1\ttx\nbogus\n"),
            [
                HomePane {
                    id: "%0".into(),
                    floor: false,
                    dead: false,
                    command: "zsh".into(),
                },
                HomePane {
                    id: "%4".into(),
                    floor: true,
                    dead: true,
                    command: "tx".into(),
                },
            ]
        );
    }

    #[test]
    fn window_panes_are_parsed_with_their_rectangles() {
        assert_eq!(
            parse_window_panes(
                "%0\t0\t1\t70\t33\ttmux\n%2\t0\tx\t70\t15\tzsh\n%1\t71\t1\t129\t38\tnvim\n"
            ),
            [
                WindowPane {
                    id: "%0".into(),
                    left: 0,
                    top: 1,
                    width: 70,
                    height: 33,
                    command: "tmux".into(),
                },
                WindowPane {
                    id: "%1".into(),
                    left: 71,
                    top: 1,
                    width: 129,
                    height: 38,
                    command: "nvim".into(),
                },
            ]
        );
    }

    #[test]
    fn kinds_round_trip_through_their_names() {
        for kind in ViewKind::ALL {
            assert_eq!(kind.as_str().parse::<ViewKind>().unwrap(), kind);
        }
        assert!("agent".parse::<ViewKind>().is_err());
        assert!(hosts_nested_attaches(ViewKind::Home));
        assert!(hosts_nested_attaches(ViewKind::Tutor));
        for kind in [
            ViewKind::Layout,
            ViewKind::Shell,
            ViewKind::Editor,
            ViewKind::Diff,
            ViewKind::Tour,
            ViewKind::Mockup,
            ViewKind::Timeline,
            ViewKind::Graph,
            ViewKind::Board,
            ViewKind::Remote,
        ] {
            assert!(!hosts_nested_attaches(kind), "{kind}");
        }
    }

    #[test]
    fn titles_become_session_names() {
        assert_eq!(sanitize("plan.md"), "plan-md");
        assert_eq!(sanitize("My plan: v2"), "My-plan--v2");
        assert_eq!(sanitize("..."), "artifact");
        assert_eq!(sanitize(""), "artifact");
        assert_eq!(sanitize(&"x".repeat(100)).len(), 64);
        assert!(tx_core::validate_name(&sanitize("é/ü")).is_ok());
    }

    #[test]
    fn split_doubles_hashes_and_gives_nvim_the_runtime() {
        let arguments = ["plan.md".to_owned()];
        let request = SplitRequest {
            target: "%3",
            direction: SplitDirection::Vertical,
            size: Some("50%"),
            program: "nvim",
            arguments: &arguments,
            working_directory: Path::new("/w/proj #1"),
        };
        assert_eq!(
            split_arguments(&request, Path::new("/d/nvim"), Path::new("/c/nvim/tx.lua")),
            [
                "split-window",
                "-v",
                "-l",
                "50%",
                "-t",
                "%3",
                "-c",
                "/w/proj ##1",
                "-P",
                "-F",
                "#{pane_id}",
                "nvim",
                "plan.md",
                "-c",
                &tx_core::host::nvim::startup(Path::new("/d/nvim"), Path::new("/c/nvim/tx.lua")),
            ]
        );
        let shell = SplitRequest {
            direction: SplitDirection::Horizontal,
            size: None,
            program: "zsh",
            arguments: &[],
            ..request
        };
        assert_eq!(
            split_arguments(&shell, Path::new("/d/nvim"), Path::new("/c/nvim/tx.lua")),
            [
                "split-window",
                "-h",
                "-t",
                "%3",
                "-c",
                "/w/proj ##1",
                "-P",
                "-F",
                "#{pane_id}",
                "zsh",
            ]
        );
    }

    #[test]
    fn parse_views_reads_every_field_and_skips_non_views() {
        let listing = "home\t1\thome\t\t\t\t1700000000.5\t/Users/me\n\
                       agent\t\t\t\t\t\t\t/w\n\
                       legacy\t1\t\t\t\t\t\t/tmp\n\
                       sh1\t1\tshell\tabc-123\ta50727bb\tqa,review\t1700000001\t/tmp/repo\n\
                       short\t1\tshell\n";
        let views = parse_views(listing);
        assert_eq!(views.len(), 2);
        assert_eq!(
            views[0],
            View {
                name: "home".to_owned(),
                kind: ViewKind::Home,
                working_directory: PathBuf::from("/Users/me"),
                tags: vec![],
                parent_id: None,
                bound: None,
                created_at: 1700000000.5,
            }
        );
        assert_eq!(
            views[1],
            View {
                name: "sh1".to_owned(),
                kind: ViewKind::Shell,
                working_directory: PathBuf::from("/tmp/repo"),
                tags: vec!["qa".to_owned(), "review".to_owned()],
                parent_id: Some("abc-123".parse().unwrap()),
                bound: Some("a50727bb".to_owned()),
                created_at: 1700000001.0,
            }
        );
    }

    /// Against a throwaway server with no config, so the operator's tmux is never loaded.
    #[test]
    fn open_list_close_and_the_core_guard_on_a_scratch_server() {
        let dir = tempfile::Builder::new()
            .prefix("txviews")
            .tempdir_in("/tmp")
            .unwrap();
        let conf = dir.path().join("tmux.conf");
        std::fs::write(&conf, "").unwrap();
        let ui = Ui::new(
            dir.path().join("tmux.sock"),
            conf,
            dir.path().join("nvim"),
            dir.path().join("config/nvim/tx.lua"),
        );
        let parent: AgentId = "11111111-2222-3333-4444-555555555555".parse().unwrap();
        // No server yet: no views, no session, and `open` below starts the server.
        match list(&ui) {
            Ok(views) => assert!(views.is_empty()),
            Err(ViewError::Tmux(tx_core::tmux::TmuxError::Spawn { .. })) => {
                eprintln!("tmux not available; skipping");
                return;
            }
            Err(error) => panic!("{error}"),
        }
        assert!(!ui.has_session("sh1"));
        let arguments = ["30".to_owned()];
        let tags = ["qa".to_owned(), "x".to_owned()];
        let request = ViewRequest {
            name: "sh1",
            kind: ViewKind::Shell,
            program: "sleep",
            arguments: &arguments,
            working_directory: Path::new("/tmp"),
            tags: &tags,
            parent_id: Some(&parent),
            bound: Some("bound-1"),
        };
        let opened = match open(&ui, &request) {
            Ok(view) => view,
            Err(ViewError::Tmux(tx_core::tmux::TmuxError::Spawn { .. })) => {
                eprintln!("tmux not available; skipping");
                return;
            }
            Err(error) => panic!("{error}"),
        };
        assert_eq!(opened.kind, ViewKind::Shell);
        assert!(matches!(open(&ui, &request), Err(ViewError::NameTaken(name)) if name == "sh1"));
        assert_eq!(
            ui.run(&[
                "display-message",
                "-p",
                "-t",
                "=sh1:",
                "#{pane_start_command}"
            ])
            .unwrap()
            .trim(),
            "sleep 30"
        );

        let hashed = dir.path().join("proj #S");
        std::fs::create_dir(&hashed).unwrap();
        let pane = split(
            &ui,
            &SplitRequest {
                target: "=sh1:",
                direction: SplitDirection::Horizontal,
                size: Some("30%"),
                program: "sleep",
                arguments: &arguments,
                working_directory: &hashed,
            },
        )
        .unwrap();
        assert!(pane.starts_with('%'), "{pane}");
        let started = ui
            .run(&[
                "display-message",
                "-p",
                "-t",
                &pane,
                "#{pane_start_command}\t#{pane_start_path}",
            ])
            .unwrap();
        assert_eq!(started.trim(), format!("sleep 30\t{}", hashed.display()));

        let listed = get(&ui, "sh1").unwrap().unwrap();
        assert_eq!(listed.parent_id.as_ref(), Some(&parent));
        assert_eq!(listed.bound.as_deref(), Some("bound-1"));
        assert_eq!(listed.tags, tags);
        assert_eq!(listed.working_directory, PathBuf::from("/tmp"));
        assert!((listed.created_at - opened.created_at).abs() < 0.001);
        assert!(ui.is_managed_session("sh1"));
        assert!(!ui.is_view("sh1"));
        assert!(!ui.is_home("sh1"));
        assert!(!ui.hosts_nested_attaches("sh1"));

        // An agent's session, as core marks it, and a plain session of the user's.
        ui.run(&["new-session", "-d", "-s", "agent", "sleep", "30"])
            .unwrap();
        ui.set_session_option("agent", CORE_ID_OPTION, parent.as_str())
            .unwrap();
        ui.run(&["new-session", "-d", "-s", "plain", "sleep", "30"])
            .unwrap();
        assert!(
            matches!(close(&ui, "agent"), Err(ViewError::OwnedByCore(name)) if name == "agent")
        );
        assert!(matches!(
            rename(&ui, "agent", "x"),
            Err(ViewError::OwnedByCore(_))
        ));
        assert!(matches!(close(&ui, "plain"), Err(ViewError::NotAView(_))));
        assert!(matches!(close(&ui, "nope"), Err(ViewError::NotFound(_))));
        assert!(matches!(
            rename(&ui, "sh1", "agent"),
            Err(ViewError::NameTaken(_))
        ));
        assert_eq!(
            list(&ui)
                .unwrap()
                .iter()
                .map(|view| view.name.as_str())
                .collect::<Vec<_>>(),
            ["sh1"]
        );

        rename(&ui, "sh1", "sh2").unwrap();
        assert!(get(&ui, "sh1").unwrap().is_none());
        assert_eq!(get(&ui, "sh2").unwrap().unwrap().kind, ViewKind::Shell);
        close(&ui, "sh2").unwrap();
        assert!(!ui.has_session("sh2"));
        assert!(ui.has_session("agent"));
        ui.quiet(&["kill-server"]);
        assert!(
            list(&ui).unwrap().is_empty(),
            "a stopped server lists no views"
        );
    }

    #[test]
    fn closing_an_nvim_view_shuts_down_nvim_cleanly_without_orphans() {
        if Command::new("nvim")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            eprintln!("nvim not available; skipping");
            return;
        }
        let dir = tempfile::Builder::new()
            .prefix("txnv")
            .tempdir_in("/tmp")
            .unwrap();
        let conf = dir.path().join("tmux.conf");
        std::fs::write(&conf, "").unwrap();
        let ui = Ui::new(
            dir.path().join("tmux.sock"),
            conf,
            dir.path().join("nvim"),
            dir.path().join("config/nvim/tx.lua"),
        );
        let marker = format!("tx-nvim-test-{}", std::process::id());
        let file = dir.path().join(&marker);
        std::fs::write(&file, "hello\n").unwrap();
        let arguments = ["--clean".to_owned(), file.to_string_lossy().into_owned()];
        let request = ViewRequest {
            name: "nvim-view",
            kind: ViewKind::Editor,
            program: "nvim",
            arguments: &arguments,
            working_directory: dir.path(),
            tags: &[],
            parent_id: None,
            bound: None,
        };
        match open(&ui, &request) {
            Ok(_) => {}
            Err(ViewError::Tmux(tx_core::tmux::TmuxError::Spawn { .. })) => {
                eprintln!("tmux not available; skipping");
                return;
            }
            Err(error) => panic!("{error}"),
        }
        let socket = ui
            .session_option("nvim-view", NVIM_SOCKET_OPTION)
            .expect("@tx-nvim-socket should be recorded on nvim views");
        let socket_path = Path::new(&socket);
        let wait_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < wait_deadline && !socket_path.exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            socket_path.exists(),
            "nvim should create its --listen socket at {socket}"
        );

        close(&ui, "nvim-view").unwrap();
        assert!(!ui.has_session("nvim-view"));
        assert!(!socket_path.exists(), "socket file should be removed");
        std::thread::sleep(Duration::from_millis(150));

        let ps = Command::new("ps")
            .args(["-eo", "pid=,command="])
            .output()
            .unwrap();
        let surviving: Vec<&str> = std::str::from_utf8(&ps.stdout)
            .unwrap_or("")
            .lines()
            .filter(|line| line.contains(&marker))
            .collect();
        assert!(
            surviving.is_empty(),
            "leaked nvim processes after views::close: {surviving:?}"
        );
        ui.quiet(&["kill-server"]);
    }
}
