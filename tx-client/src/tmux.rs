//! The UI-side tmux helper. Every call is `tmux -S <socket> -f <conf> …` against the core's
//! private server; the core's own `Tmux` is never reached into. Parsers are pure.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tx_core::TxCore;
use tx_core::plugin::external::PLUGIN_GIVEN_ENV;

use crate::views::{
    HOME_FLOOR_OPTION, KIND_OPTION, LIST_FORMAT, VIEW_OPTION, View, ViewKind, parse_views,
};

/// Under `<config>/nvim/`: the user's own lua file for nvim views.
pub const NVIM_USER_FILE: &str = "tx.lua";

const BINARY: &str = "tmux";
/// The line between two commands' output in a batched call.
const BATCH_SEPARATOR: &str = "__TX_BATCH_SEP__";
/// The nvim runtime directory (`<data>/nvim`, `lua/` and `plugin/`), prepended to every nvim
/// view's runtimepath by `views::open`.
pub const NVIM_RESOURCE: &str = "nvim";
const LABEL_REV_OPTION: &str = "@tx-label-rev";
/// The `TERM` of the client by which the timeline's preview sizes an agent: its
/// `client_termname`, which tells it from every other client, with or without a terminal.
pub const PREVIEW_CLIENT_TERM: &str = "tx-preview";
/// A view's session option naming the agent of this machine it stands for: tile headers and agent
/// shortcuts treat the view as that agent.
pub const SHOWS_OPTION: &str = "@tx-shows";
/// Pane or session option carrying a comma-separated list of short labels rendered as flush-right
/// chips on pane borders.
pub const BADGE_OPTION: &str = "@tx-badge";
const STATUS_MILLISECONDS: &str = "5000";

/// The popup palette (the picker's and prefix+A's).
pub use crate::palette::{ACCENT_HEX, BG_DEEP_HEX, DIM_FG_HEX, FG_HEX, WORKING_HEX};

#[derive(Debug, thiserror::Error)]
pub enum UiError {
    #[error("tmux {args} failed: {stderr}")]
    Failed { args: String, stderr: String },
    #[error("could not run tmux: {0}")]
    Spawn(std::io::Error),
    #[error("no terminal client to switch")]
    NoClient,
    #[error("invalid popup dimension: {0}")]
    InvalidDimension(String),
    #[error("terminal too small for a popup")]
    PopupTooSmall,
}

impl UiError {
    /// tmux found no server behind the socket (none started yet, or it quit with its last
    /// session): no sessions. Core's rule (`tx-core/src/tmux.rs`, `is_no_server`, `server_quit`).
    pub fn is_no_server(&self) -> bool {
        let UiError::Failed { stderr, .. } = self else {
            return false;
        };
        stderr.starts_with("no server running on ")
            || (stderr.starts_with("error connecting to ")
                && stderr.ends_with("(No such file or directory)"))
            || stderr == "server exited unexpectedly"
    }
}

/// What one pane shows, as far as its label is concerned.
pub struct PaneLabelSnapshot {
    /// The pane's remote option.
    pub remote: Option<String>,
    /// The pane's own [`BADGE_OPTION`].
    pub badge: Option<String>,
    /// The session nested in the pane, and that session's `@tx-id`.
    pub inner: Option<(String, Option<String>)>,
}

/// One pane that surfaces a nested session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub host: String,
    pub window_index: String,
    pub window_name: String,
    pub pane_id: String,
    pub pane_index: String,
}

/// The outer terminal client and view session that a (possibly nested) client ultimately renders
/// into, plus the pane in that view hosting the nested chain when the starting client was nested.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OuterClient {
    pub client: String,
    pub session: String,
    pub hosting_pane: Option<String>,
}

/// Where [`Ui::focus_session`] goes: `pane` (a tmux target), and the terminal client to switch to
/// it when it is outside the session that client is on.
struct FocusTarget {
    pane: String,
    switch: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Ui {
    socket: PathBuf,
    conf: PathBuf,
    /// `<data>/nvim`, what `tx update` materialises the `nvim/` resources into.
    nvim_runtime: PathBuf,
    /// The variables of this process's environment that no tmux call inherits, next to
    /// [`PLUGIN_GIVEN_ENV`], which names them: the core's `given`.
    withheld: Vec<String>,
    nvim_user_file: PathBuf,
}

/// An exact session target for pane-typed `-t` (`show-options`, `set-option`, `display-message`).
fn exact_session_pane(name: &str) -> String {
    format!("={name}:")
}

fn non_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

/// Inner session name → every pane surfacing it, in first-seen order.
pub type AttachmentMap = Vec<(String, Vec<Location>)>;

/// What a list of the server's sessions shows, read in one tmux call.
pub struct ListSnapshot {
    /// What [`crate::views::list`] returns.
    pub views: Vec<View>,
    /// Session name → `$N` id for every live session.
    pub targets: HashMap<String, String>,
    pub attachments: AttachmentMap,
}

/// Usable window on one terminal client.
pub struct PopupArea {
    pub columns: usize,
    pub rows: usize,
    status: usize,
    client_pid: u32,
}

impl Ui {
    /// Bound to the core's server. Like core's own tmux calls, its calls are made without the
    /// variables that were added to this process's environment on the way to it: the call that
    /// starts the server gives it its environment, which every pane inherits, and a plugin
    /// program's own variables are not the server's.
    pub fn from_core(core: &TxCore) -> Self {
        let config = core.config();
        Self {
            withheld: config.given.clone(),
            ..Self::new(
                core.socket_path().to_path_buf(),
                config.tmux_conf_path(),
                config.directories.data.join(NVIM_RESOURCE),
                config
                    .directories
                    .config
                    .join(NVIM_RESOURCE)
                    .join(NVIM_USER_FILE),
            )
        }
    }

    /// Bound to a socket, config, nvim runtime and user nvim file of the caller's choosing
    /// (scratch servers in tests).
    pub fn new(
        socket: PathBuf,
        conf: PathBuf,
        nvim_runtime: PathBuf,
        nvim_user_file: PathBuf,
    ) -> Self {
        Self {
            socket,
            conf,
            nvim_runtime,
            nvim_user_file,
            withheld: Vec::new(),
        }
    }

    pub(crate) fn server(&self) -> tx_core::host::sessions::Server {
        tx_core::host::sessions::Server::new(
            tx_core::tmux::Tmux::new(BINARY, &self.socket, &self.conf).withholding(&self.withheld),
            self.nvim_runtime.clone(),
            self.nvim_user_file.clone(),
        )
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The server's socket, as text for a shell command.
    pub(crate) fn socket_text(&self) -> String {
        self.socket.to_string_lossy().into_owned()
    }

    /// The runtime directory holding the tmux socket (and per-view nvim RPC sockets).
    pub fn runtime_dir(&self) -> PathBuf {
        self.socket
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("/tmp"))
            .to_path_buf()
    }

    pub fn nvim_runtime(&self) -> &Path {
        &self.nvim_runtime
    }

    /// The user's own lua file (`<config>/nvim/tx.lua`), which every nvim view runs after tx's
    /// runtime when it exists.
    pub fn nvim_user_file(&self) -> &Path {
        &self.nvim_user_file
    }

    pub fn argv(&self, args: &[&str]) -> Vec<OsString> {
        let mut argv: Vec<OsString> = vec![
            "-S".into(),
            self.socket.clone().into_os_string(),
            "-f".into(),
            self.conf.clone().into_os_string(),
        ];
        argv.extend(args.iter().map(OsString::from));
        argv
    }

    /// One tmux call, not yet made: this process's environment without the withheld variables
    /// and without the one that lists them.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BINARY);
        command
            .args(self.argv(args))
            .stdin(Stdio::null())
            .env_remove(PLUGIN_GIVEN_ENV);
        for name in &self.withheld {
            command.env_remove(name);
        }
        command
    }

    pub fn run(&self, args: &[&str]) -> Result<String, UiError> {
        let output = self.command(args).output().map_err(UiError::Spawn)?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        // tmux reports an error in a sourced file on stdout (`<file>:<line>: <reason>`).
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(UiError::Failed {
            args: args.join(" "),
            stderr: if stderr.is_empty() {
                String::from_utf8_lossy(&output.stdout).trim().to_owned()
            } else {
                stderr
            },
        })
    }

    /// `(succeeded, stdout)`; a tmux that cannot be spawned is `(false, "")`.
    pub fn quiet(&self, args: &[&str]) -> (bool, String) {
        match self.command(args).output() {
            Ok(output) => (
                output.status.success(),
                String::from_utf8_lossy(&output.stdout).into_owned(),
            ),
            Err(_) => (false, String::new()),
        }
    }

    /// Whether this process runs inside a client of the core's server (`$TMUX`'s socket).
    pub fn inside(&self) -> bool {
        self.inside_with(std::env::var("TMUX").ok().as_deref())
    }

    fn inside_with(&self, tmux_env: Option<&str>) -> bool {
        tmux_env
            .and_then(|value| value.split(',').next())
            .is_some_and(|socket| !socket.is_empty() && Path::new(socket) == self.socket)
    }

    pub fn display_message(&self, fmt: &str, target: Option<&str>) -> Option<String> {
        let mut args = vec!["display-message"];
        if let Some(target) = target {
            args.extend(["-t", target]);
        }
        args.extend(["-p", fmt]);
        non_empty(self.quiet(&args).1.trim())
    }

    pub fn has_session(&self, name: &str) -> bool {
        self.quiet(&["has-session", "-t", &format!("={name}")]).0
    }

    /// The historical marker covers layouts and programs managed without an agent record.
    pub fn is_managed_session(&self, name: &str) -> bool {
        self.session_option(name, VIEW_OPTION).as_deref() == Some("1")
    }

    pub fn is_view(&self, name: &str) -> bool {
        self.is_managed_session(name) && self.view_kind(name).is_some_and(ViewKind::is_attachable)
    }

    pub fn view_kind(&self, name: &str) -> Option<ViewKind> {
        self.session_option(name, KIND_OPTION)?.parse().ok()
    }

    /// The home base (`@tx-view-kind home`).
    pub fn is_home(&self, name: &str) -> bool {
        self.view_kind(name) == Some(ViewKind::Home)
    }

    /// A view whose shell panes may be replaced by a nested attach (the picker's Enter).
    pub fn hosts_nested_attaches(&self, name: &str) -> bool {
        self.view_kind(name)
            .is_some_and(crate::views::hosts_nested_attaches)
    }

    pub fn session_option(&self, name: &str, option: &str) -> Option<String> {
        let target = exact_session_pane(name);
        non_empty(
            self.quiet(&["show-options", "-vqt", &target, option])
                .1
                .trim(),
        )
    }

    /// [`Self::session_option`] for several options of one session, in one tmux call.
    pub fn session_options<const COUNT: usize>(
        &self,
        name: &str,
        options: [&str; COUNT],
    ) -> [Option<String>; COUNT] {
        let target = exact_session_pane(name);
        let commands = options.map(|option| ["show-options", "-vqt", &target, option]);
        let (_, sections) = self.quiet_batch(&commands.each_ref().map(<[&str; 4]>::as_slice));
        std::array::from_fn(|index| non_empty(sections[index].trim()))
    }

    pub fn set_session_option(&self, name: &str, option: &str, value: &str) -> Result<(), UiError> {
        self.run(&["set-option", "-t", &exact_session_pane(name), option, value])
            .map(drop)
    }

    /// Runs several tmux commands in a single subprocess (`cmd1 ; sep ; cmd2 ; …`), returning one
    /// output section per command.
    pub fn quiet_batch(&self, commands: &[&[&str]]) -> (bool, Vec<String>) {
        if commands.is_empty() {
            return (true, Vec::new());
        }
        let (ok, stdout) = self.quiet(&batch_args(commands));
        (
            ok,
            split_batch_output(&stdout, BATCH_SEPARATOR, commands.len()),
        )
    }

    pub fn pane_option(&self, pane: &str, option: &str) -> Option<String> {
        non_empty(
            self.quiet(&["show-options", "-p", "-vqt", pane, option])
                .1
                .trim(),
        )
    }

    /// Session name → `$N` id for every live session; empty when there is no server.
    pub fn live_targets(&self) -> HashMap<String, String> {
        let (_, out) = self.quiet(&["list-sessions", "-F", "#{session_name}\t#{session_id}"]);
        out.lines()
            .filter_map(|line| line.split_once('\t'))
            .map(|(name, id)| (name.to_owned(), id.to_owned()))
            .collect()
    }

    /// The view listing, [`Self::live_targets`] and the attachment map in a single batched tmux
    /// call. Fails only as the view listing alone does: a later command that fails leaves its
    /// part empty.
    pub fn list_snapshot(&self) -> Result<ListSnapshot, UiError> {
        let view_listing: &[&str] = &["list-sessions", "-F", LIST_FORMAT];
        let commands: [&[&str]; 4] = [
            view_listing,
            &["list-sessions", "-F", "#{session_name}\t#{session_id}"],
            &["list-clients", "-F", "#{client_tty}\t#{client_session}"],
            &[
                "list-panes",
                "-a",
                "-F",
                "#{pane_tty}\t#{session_name}\t#{window_index}\t#{window_name}\t#{pane_id}\t#{pane_index}",
            ],
        ];
        let output = self
            .command(&batch_args(&commands))
            .output()
            .map_err(UiError::Spawn)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        // tmux stops at the first command that fails: no separator, so it was the view listing.
        if !output.status.success() && !stdout.contains(BATCH_SEPARATOR) {
            let error = UiError::Failed {
                args: view_listing.join(" "),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            };
            if !error.is_no_server() {
                return Err(error);
            }
        }
        let sections = split_batch_output(&stdout, BATCH_SEPARATOR, commands.len());
        let targets = sections[1]
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .map(|(name, id)| (name.to_owned(), id.to_owned()))
            .collect();
        Ok(ListSnapshot {
            views: parse_views(&sections[0]),
            targets,
            attachments: group_attachments(parse_attachment_join(&sections[2], &sections[3])),
        })
    }

    /// Every tmux session name that currently has at least one client attached (nested view pane,
    /// popup, or direct bare terminal). Empty when there is no server or no clients.
    pub fn attached_sessions(&self) -> HashSet<String> {
        let (_, output) = self.quiet(&["list-clients", "-F", "#{?client_tty,#{client_session},}"]);
        parse_attached_sessions(&output)
    }

    /// Whether tmux currently has at least one client attached to `session`.
    pub fn session_attached(&self, session: &str) -> bool {
        let (ok, output) = self.quiet(&[
            "display-message",
            "-p",
            "-t",
            &exact_session_pane(session),
            "#{session_attached}",
        ]);
        ok && output.trim().parse::<u64>().unwrap_or(0) > 0
    }

    pub(crate) fn attachment_join(&self) -> Vec<(String, Location)> {
        let (_, sections) = self.quiet_batch(&[
            &["list-clients", "-F", "#{client_tty}\t#{client_session}"],
            &[
                "list-panes",
                "-a",
                "-F",
                "#{pane_tty}\t#{session_name}\t#{window_index}\t#{window_name}\t#{pane_id}\t#{pane_index}",
            ],
        ]);
        parse_attachment_join(&sections[0], &sections[1])
    }

    /// Fetches what `_pane-label` needs to know about a pane in a single batched tmux call. The
    /// inner session's own options are a second call ([`Self::session_options`]): which session
    /// that is follows from this one, and a `#{@option}` in a format would also find a value set
    /// on its active pane or window, or globally.
    pub fn pane_label_snapshot(&self, pane_id: &str, remote_option: &str) -> PaneLabelSnapshot {
        let (_, sections) = self.quiet_batch(&[
            &["show-options", "-p", "-vqt", pane_id, remote_option],
            &["show-options", "-p", "-vqt", pane_id, BADGE_OPTION],
            &["list-clients", "-F", "#{client_tty}\t#{client_session}"],
            &[
                "list-panes",
                "-a",
                "-F",
                "#{pane_tty}\t#{session_name}\t#{window_index}\t#{window_name}\t#{pane_id}\t#{pane_index}",
            ],
            &["list-sessions", "-F", "#{session_name}\t#{@tx-id}"],
        ]);
        let inner = parse_attachment_join(&sections[2], &sections[3])
            .into_iter()
            .find(|(_, location)| location.pane_id == pane_id)
            .map(|(session_name, _)| {
                let tx_id = sections[4].lines().find_map(|line| {
                    let (name, id) = line.split_once('\t')?;
                    (name == session_name).then(|| non_empty(id)).flatten()
                });
                (session_name, tx_id)
            });
        PaneLabelSnapshot {
            remote: non_empty(sections[0].trim()),
            badge: non_empty(sections[1].trim()),
            inner,
        }
    }

    /// Inner session name → every pane surfacing it, in (host, window, pane) order; entries keep
    /// first-seen order.
    pub fn attachment_map(&self) -> Vec<(String, Vec<Location>)> {
        group_attachments(self.attachment_join())
    }

    /// Every pane surfacing `name`; empty when detached or attached from a bare terminal.
    pub fn attached_to(&self, name: &str) -> Vec<Location> {
        self.attachment_map()
            .into_iter()
            .find(|(inner, _)| inner == name)
            .map(|(_, locations)| locations)
            .unwrap_or_default()
    }

    /// The session the agent shortcuts (prefix+e, f, u, X) act on from `pane`: the one nested in
    /// it (a home tile), else its own; a view standing for a local agent ([`SHOWS_OPTION`]) stands
    /// for that agent.
    pub fn session_in_pane(&self, pane_id: &str) -> Option<String> {
        let session = self
            .inner_for_pane(pane_id)
            .or_else(|| self.display_message("#{session_name}", Some(pane_id)))?;
        Some(
            self.session_option(&session, SHOWS_OPTION)
                .unwrap_or(session),
        )
    }

    /// Which inner session is nested in this pane (the join, inverted).
    pub fn inner_for_pane(&self, pane_id: &str) -> Option<String> {
        self.attachment_join()
            .into_iter()
            .find(|(_, location)| location.pane_id == pane_id)
            .map(|(inner, _)| inner)
    }

    /// A pane hosting `name` as `host:window.pane`, preferring a host in the comma-separated
    /// `prefer`, else the first.
    pub fn pane_for_session(&self, name: &str, prefer: &str) -> Option<String> {
        let preferred: Vec<&str> = prefer.split(',').filter(|item| !item.is_empty()).collect();
        let locations = self.attached_to(name);
        let chosen = locations
            .iter()
            .find(|loc| preferred.contains(&loc.host.as_str()))
            .or_else(|| locations.first())?;
        Some(format!(
            "{}:{}.{}",
            chosen.host, chosen.window_index, chosen.pane_index
        ))
    }

    /// The session this process runs in; `None` outside the core's server.
    pub fn current_session_name(&self) -> Option<String> {
        if !self.inside() {
            return None;
        }
        self.display_message("#S", None)
    }

    pub fn current_pane_id(&self) -> Option<String> {
        self.display_message("#{pane_id}", None)
    }

    /// Switches the terminal this process is shown on to the session `name`. A bare
    /// `switch-client` moves the most recently active client of the caller's session, and for a
    /// session surfaced only in a nested pane (an agent shown in `home`) that is the nested client:
    /// switched to its own host it nests the view in itself, and the window collapses to 1x1. So
    /// the caller's client is walked up to its outer (terminal) client and named with `-c`.
    pub fn switch_client(&self, name: &str) -> Result<(), UiError> {
        let client = self.terminal_client()?;
        self.run(&["switch-client", "-c", &client, "-t", &format!("={name}")])
            .map(drop)
    }

    /// The outer (terminal) client this process is shown on, walked up from the caller's client.
    pub fn terminal_client(&self) -> Result<String, UiError> {
        self.display_message("#{client_name}", None)
            .and_then(|client| self.outer_client(&client))
            .or_else(|| self.outer_client(&self.client_for_pane(&self.current_pane_id()?)?))
            .map(|(client, _)| client)
            .ok_or(UiError::NoClient)
    }

    /// The real-terminal client that ultimately shows `client`, with its session.
    pub fn outer_client(&self, client: &str) -> Option<(String, String)> {
        self.resolve_outer_client(client)
            .map(|outer| (outer.client, outer.session))
    }

    /// The real-terminal client and view session that ultimately show `client`, together with the
    /// hosting pane inside that view when `client` was nested.
    pub fn resolve_outer_client(&self, client: &str) -> Option<OuterClient> {
        let (_, sections) = self.quiet_batch(&[
            &[
                "list-clients",
                "-F",
                "#{?client_tty,#{client_name}\t#{client_tty}\t#{client_session}\t#{client_activity},}",
            ],
            &[
                "list-panes",
                "-a",
                "-F",
                "#{pane_tty}\t#{session_name}\t#{pane_id}",
            ],
        ]);
        walk_to_outer_client_with_pane(&sections[0], &sections[1], client)
    }

    /// The most recently active client attached to `pane`'s session.
    pub fn client_for_pane(&self, pane: &str) -> Option<String> {
        let session = self.display_message("#S", Some(pane))?;
        let (_, clients) = self.quiet(&[
            "list-clients",
            "-t",
            &format!("={session}"),
            "-F",
            "#{?client_tty,#{client_activity}\t#{client_name},}",
        ]);
        clients
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .max_by_key(|(activity, _)| activity.trim().parse::<i64>().unwrap_or(0))
            .map(|(_, client)| client.to_owned())
    }

    /// `detach-client` of the client viewing `session` that was active last: the one whose key
    /// asked for it. Another terminal viewing the same session stays.
    /// shortcut: `client_activity` counts whole seconds, so two screens pressing in the same
    /// second may detach the other's; a resident session per client would remove the guess.
    pub fn detach_latest_client(&self, session: &str) -> Result<(), UiError> {
        let listing = self.run(&[
            "list-clients",
            "-t",
            &format!("={session}"),
            "-F",
            "#{client_activity} #{client_name}",
        ])?;
        match listing
            .lines()
            .filter_map(|line| line.split_once(' '))
            .max_by_key(|(activity, _)| activity.parse::<u64>().ok())
        {
            Some((_, client)) => self.run(&["detach-client", "-t", client]).map(drop),
            None => Ok(()),
        }
    }

    pub fn select_window(&self, target: &str) -> bool {
        self.quiet(&["select-window", "-t", target]).0
    }

    pub fn select_pane(&self, target: &str) -> bool {
        self.quiet(&["select-pane", "-t", target]).0
    }

    /// Replace a pane's process with `command` (`respawn-pane -k`).
    pub fn respawn_pane(&self, pane: &str, command: &str) -> Result<(), UiError> {
        self.run(&["respawn-pane", "-k", "-t", pane, command])
            .map(drop)
    }

    /// `run-shell -b`, with `#` doubled so tmux runs `command` verbatim rather than
    /// expanding it as a format. Not before `[`: the expansion keeps `#[` (a style, as in a
    /// popup title) as it is, but would keep a doubled `##[` doubled.
    pub fn run_shell_background(&self, command: &str) -> Result<(), UiError> {
        let escaped = command.replace('#', "##").replace("##[", "#[");
        self.run(&["run-shell", "-b", &escaped]).map(drop)
    }

    /// Echo `msg` to stderr and show it on `client`'s status line (best effort).
    pub fn display_status(&self, client: &str, msg: &str) {
        eprintln!("{msg}");
        self.quiet(&[
            "display-message",
            "-c",
            client,
            "-d",
            STATUS_MILLISECONDS,
            msg,
        ]);
    }

    /// Redraw the pane-border labels now: tmux caches a `#()` job by its command text, so
    /// bumping `@tx-label-rev` (part of the label's command) forces a fresh one.
    pub fn refresh_labels(&self) {
        let revision = tx_core::events::now().to_string();
        self.quiet(&["set-option", "-g", LABEL_REV_OPTION, &revision]);
        let (_, clients) = self.quiet(&["list-clients", "-F", "#{client_name}"]);
        for client in clients.lines() {
            self.quiet(&["refresh-client", "-t", client]);
        }
    }

    /// Replace this process with `tmux attach-session -t target`, `$TMUX` removed. Returns only
    /// when the exec failed.
    pub fn attach_exec(&self, target: &str) -> std::io::Error {
        self.command(&["attach-session", "-t", target])
            .stdin(Stdio::inherit())
            .env_remove("TMUX")
            .exec()
    }

    /// A bash script that nest-attaches `target`, then falls back to a shell.
    pub fn nest_attach_script(&self, target: &str) -> String {
        format!(
            "set -m; TMUX= tmux -S {} attach -t {}; exec ${{SHELL:-zsh}}",
            shell_quote(&self.socket.to_string_lossy()),
            shell_quote(target),
        )
    }

    /// `nest_attach_script` as one shell command for a pane.
    pub fn nest_attach_command(&self, target: &str) -> String {
        format!("bash -c {}", shell_quote(&self.nest_attach_script(target)))
    }

    /// A pane command that nest-attaches `target` and ends with the attach: the home's floor
    /// brings its TUI back once the pane dies. Uses `exec` so no idle bash wrapper stays resident.
    pub fn nest_attach_only_command(&self, target: &str) -> String {
        let script = format!(
            "set -m; TMUX= exec tmux -S {} attach -t {}",
            shell_quote(&self.socket.to_string_lossy()),
            shell_quote(target),
        );
        format!("bash -c {}", shell_quote(&script))
    }

    /// Focus the pane showing session `name` for the terminal `client` is shown on. `client` may
    /// be a nested client, so the client to move is its outer one. A pane in the outer client's
    /// session is selected in place, also when the session shows in it through another nested one
    /// (an agent in the peek session); one in another plain session gets the outer client switched
    /// to it; one in another view that hosts nested attaches (home, tutor), or in a session that
    /// is itself nested elsewhere, is reported, not switched to. `Err` is the reason, for the user.
    pub fn focus_session(&self, client: &str, name: &str) -> Result<(), String> {
        let FocusTarget { pane, switch } = self.focus_target(client, name)?;
        let focused = match switch {
            Some(outer) => {
                self.quiet(&["switch-client", "-c", &outer, "-t", &pane])
                    .0
            }
            None => self.select_window(&pane) && self.select_pane(&pane),
        };
        if focused {
            Ok(())
        } else {
            Err(format!("tmux could not focus {pane}"))
        }
    }

    /// Whether [`Ui::focus_session`] has a pane to go to for `display_name` (`name` or
    /// `<host>:<agent>`), moving nothing and opening no remote proxy. For a list in a popup, which
    /// has to know before it closes. `Err` is the reason, for the user.
    pub fn check_focus(&self, client: &str, display_name: &str) -> Result<(), String> {
        self.focus_target(client, &tmux_session_name(display_name))
            .map(drop)
    }

    fn focus_target(&self, client: &str, name: &str) -> Result<FocusTarget, String> {
        let (outer, outer_session) = self
            .outer_client(client)
            .ok_or_else(|| "no terminal client to move".to_owned())?;
        if let Some(pane) = self.hosting_pane_in(&outer_session, name) {
            return Ok(FocusTarget { pane, switch: None });
        }
        let pane = self
            .pane_for_session(name, "")
            .ok_or_else(|| "not attached to any pane".to_owned())?;
        let host = pane.split(':').next().unwrap_or_default();
        if self.hosts_nested_attaches(host) || !self.attached_to(host).is_empty() {
            return Err(format!("attached in view {host}, not in {outer_session}"));
        }
        Ok(FocusTarget {
            pane: format!("={pane}"),
            switch: Some(outer),
        })
    }

    /// Re-host `pane` on a nested attach of session `name`; what ran there ends. Never an
    /// agent's own pane (its session carries `@tx-id`), never a remote proxy's own pane
    /// (`ViewKind::Remote`), and never a session nested into itself. The home's floor pane gets
    /// the attach alone, so its TUI comes back when the attach ends; any other pane falls back to
    /// a shell. `Err` is the reason, for the user.
    pub fn attach_into(&self, pane: &str, name: &str) -> Result<(), String> {
        let session = self.display_message("#S", Some(pane)).unwrap_or_default();
        if self.display_message("#{@tx-id}", Some(pane)).is_some() {
            return Err(format!("{session} is an agent's own pane"));
        }
        if !session.is_empty() && self.view_kind(&session) == Some(ViewKind::Remote) {
            return Err(format!("{session} is a remote agent's own pane"));
        }
        if !session.is_empty() && session == name {
            return Err(format!("cannot attach {name} into its own pane"));
        }
        let target = format!("={name}");
        let command = if self.pane_option(pane, HOME_FLOOR_OPTION).is_some() {
            self.nest_attach_only_command(&target)
        } else {
            self.nest_attach_command(&target)
        };
        self.respawn_pane(pane, &command)
            .map_err(|error| error.to_string())
    }

    /// The window visible on this client, excluding its status rows. A shared window can
    /// be larger than the client. `display-message -c` can expand another client's formats.
    pub fn popup_area(&self, client: &str) -> Option<PopupArea> {
        let (_, clients) = self.quiet(&[
            "list-clients", "-F",
            "#{client_name}\t#{client_width}\t#{client_height}\t#{window_width}\t#{window_height}\t#{status}\t#{client_pid}",
        ]);
        clients.lines().find_map(|line| {
            let mut fields = line.split('\t');
            (fields.next()? == client).then_some(())?;
            let columns: usize = fields.next()?.parse().ok()?;
            let rows: usize = fields.next()?.parse().ok()?;
            let width = fields.next()?.parse().ok()?;
            let height = fields.next()?.parse().ok()?;
            let status = match fields.next()? {
                "off" => 0,
                "on" => 1,
                count => count.parse().ok()?,
            };
            Some(PopupArea {
                columns: columns.min(width),
                rows: rows.saturating_sub(status).min(height),
                status,
                client_pid: fields.next()?.parse().ok()?,
            })
        })
    }

    /// Fit a bordered popup to the firing client before asking tmux to display it.
    /// `options` ends with the shell command and may include -EE, a title or a target pane.
    pub fn popup(
        &self,
        client: &str,
        width: &str,
        height: &str,
        y: &str,
        options: &[&str],
    ) -> Result<(), UiError> {
        let area = self.popup_area(client).ok_or(UiError::NoClient)?;
        let popup = popup_args(area, client, width, height, y, options)?;
        let result = self.run(&popup.args());
        // A failed display-popup skips any following tmux commands in the same list.
        if let Some(cleanup) = popup.cleanup() {
            self.run(&cleanup)?;
        }
        result.map(drop)
    }

    /// A centred popup with the shared theme's title.
    pub fn display_popup(
        &self,
        client: &str,
        width: &str,
        height: &str,
        title: &str,
        command: &str,
    ) -> Result<(), UiError> {
        self.popup(
            client,
            width,
            height,
            "C",
            &["-E", "-T", &crate::theme::popup_title(title), command],
        )
    }
}

/// Percentages are relative to the usable window. A border needs at least one cell inside.
fn dimension(request: &str, available: usize) -> Result<usize, UiError> {
    if available < 3 {
        return Err(UiError::PopupTooSmall);
    }
    let percent = request.strip_suffix('%');
    let value = percent
        .unwrap_or(request)
        .parse::<usize>()
        .map_err(|_| UiError::InvalidDimension(request.to_owned()))?;
    let size = if percent.is_some() {
        available * value.min(100) / 100
    } else {
        value
    };
    Ok(size.clamp(3, available))
}

pub(crate) struct PopupCommand {
    words: Vec<String>,
    hook: Option<String>,
}

impl PopupCommand {
    pub fn args(&self) -> Vec<&str> {
        self.words.iter().map(String::as_str).collect()
    }

    pub fn cleanup(&self) -> Option<[&str; 3]> {
        self.hook.as_deref().map(|name| ["set-hook", "-gu", name])
    }
}

pub(crate) fn popup_args(
    area: PopupArea,
    client: &str,
    width: &str,
    height: &str,
    y: &str,
    options: &[&str],
) -> Result<PopupCommand, UiError> {
    let width = dimension(width, area.columns)?;
    let height = dimension(height, area.rows)?;
    // Numeric -y is the popup's bottom edge. A value smaller than its height pins it to the top.
    let bottom = match y {
        "C" => (area.rows + height) / 2,
        _ => dimension(y, area.rows)?.max(height),
    };
    let mut words = Vec::new();
    // tmux resizes an open popup against the entire terminal and has no in-place resize
    // command. Dismiss only this client's popup if its bottom would overlap the status bar.
    let hook = (area.status > 0).then(|| {
        let name = format!("client-resized[{}]", std::process::id());
        let pid = area.client_pid;
        let minimum = bottom + area.status;
        // A nested attach can be tmux's current client during the outer resize.
        // Look up the original client in the client loop and target it explicitly.
        // `e|<` compares numbers; a plain `<` compares text, where 103 rows are fewer than 31.
        let condition = "#{L:#{?#{==:#{client_pid},PID},#{e|<:#{client_height},MINIMUM},}}"
            .replace("PID", &pid.to_string())
            .replace("MINIMUM", &minimum.to_string());
        let command = format!(
            r#"if-shell -F "{condition}" {{ display-popup -C -c {} }}"#,
            shell_quote(client)
        );
        words.extend(["set-hook", "-g", &name, &command, ";"].map(str::to_owned));
        name
    });
    words.extend(
        [
            "display-popup",
            "-c",
            client,
            "-w",
            &width.to_string(),
            "-h",
            &height.to_string(),
            "-y",
            &bottom.to_string(),
        ]
        .map(str::to_owned),
    );
    words.extend(options.iter().map(|word| (*word).to_owned()));
    Ok(PopupCommand { words, hook })
}

/// The popup's attach command: this server's socket, `$TMUX` cleared, no fallback shell, so
/// detaching closes the popup.
pub fn popup_attach_command(socket: &str, session: &str) -> String {
    format!(
        "TMUX= tmux -S {} attach -t {}",
        shell_quote(socket),
        shell_quote(session)
    )
}

/// Maps a display name (`name` or `<host>:<agent>`) to the local tmux session name
/// (`name` or `<agent>@<host>`).
pub fn tmux_session_name(display_name: &str) -> Cow<'_, str> {
    match crate::remote::split_target(display_name) {
        Some((host, agent)) => Cow::Owned(crate::remote::proxy_session_name(host, agent)),
        None => Cow::Borrowed(display_name),
    }
}

/// Whether `display_name` (a local session or `<host>:<agent>` remote target) currently has an
/// attached client in `attached`.
pub fn is_attached(display_name: &str, attached: &HashSet<String>) -> bool {
    attached.contains(tmux_session_name(display_name).as_ref())
}

/// Session names from `list-clients -F '#{client_session}'`.
pub fn parse_attached_sessions(output: &str) -> HashSet<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|session| !session.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `(inner session, hosting pane)` for every pane whose tty is a client's tty. A pane hosting
/// its own session is dropped.
pub fn parse_attachment_join(clients: &str, panes: &str) -> Vec<(String, Location)> {
    let mut session_by_tty: HashMap<&str, &str> = HashMap::new();
    for line in clients.lines() {
        if let Some((tty, session)) = line.split_once('\t')
            && !tty.is_empty()
        {
            session_by_tty.insert(tty, session);
        }
    }
    let mut out = Vec::new();
    for line in panes.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        let [
            pane_tty,
            host,
            window_index,
            window_name,
            pane_id,
            pane_index,
        ] = fields.as_slice()
        else {
            continue;
        };
        if let Some(inner) = session_by_tty.get(pane_tty)
            && !inner.is_empty()
            && inner != host
        {
            out.push((
                (*inner).to_owned(),
                Location {
                    host: (*host).to_owned(),
                    window_index: (*window_index).to_owned(),
                    window_name: (*window_name).to_owned(),
                    pane_id: (*pane_id).to_owned(),
                    pane_index: (*pane_index).to_owned(),
                },
            ));
        }
    }
    out
}

fn group_attachments(join: Vec<(String, Location)>) -> Vec<(String, Vec<Location>)> {
    let mut mapping: Vec<(String, Vec<Location>)> = Vec::new();
    for (inner, location) in join {
        match mapping.iter_mut().find(|(name, _)| *name == inner) {
            Some((_, locations)) => locations.push(location),
            None => mapping.push((inner, vec![location])),
        }
    }
    for (_, locations) in &mut mapping {
        locations.sort_by_cached_key(|loc| {
            (
                loc.host.clone(),
                format!("{:0>8}", loc.window_index),
                format!("{:0>8}", loc.pane_index),
            )
        });
    }
    mapping
}

/// A client whose tty is some pane's tty is nested in that pane, so the walk ascends to the most
/// recently active client of that pane's session until the tty belongs to no pane. `None` when
/// the chain ends without a terminal client (a view nested in itself loops until the cap).
pub fn walk_to_outer_client(clients: &str, panes: &str, client: &str) -> Option<(String, String)> {
    walk_to_outer_client_with_pane(clients, panes, client)
        .map(|outer| (outer.client, outer.session))
}

/// Like [`walk_to_outer_client`], also returning the hosting pane id in the outer view session
/// when `panes` includes a third `pane_id` column (`#{pane_tty}\t#{session_name}\t#{pane_id}`).
pub fn walk_to_outer_client_with_pane(
    clients: &str,
    panes: &str,
    client: &str,
) -> Option<OuterClient> {
    let clients: Vec<(&str, &str, &str, i64)> = clients
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            let [name, tty, session, activity] = fields.as_slice() else {
                return None;
            };
            Some((*name, *tty, *session, activity.trim().parse().unwrap_or(0)))
        })
        .collect();
    let pane_rows: Vec<(&str, &str, Option<&str>)> = panes
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            match fields.as_slice() {
                [tty, session] => Some((*tty, *session, None)),
                [tty, session, pane_id] => {
                    Some((*tty, *session, (!pane_id.is_empty()).then_some(*pane_id)))
                }
                _ => None,
            }
        })
        .collect();
    let mut current = clients.iter().find(|(name, ..)| *name == client)?;
    let mut hosting_pane: Option<&str> = None;
    for _ in 0..16 {
        let Some((_, hosting_session, pane_id)) =
            pane_rows.iter().find(|(tty, ..)| *tty == current.1)
        else {
            return Some(OuterClient {
                client: current.0.to_owned(),
                session: current.2.to_owned(),
                hosting_pane: hosting_pane.map(str::to_owned),
            });
        };
        hosting_pane = *pane_id;
        current = clients
            .iter()
            .filter(|(.., session, _)| session == hosting_session)
            .max_by_key(|(.., activity)| *activity)?;
    }
    None
}

/// POSIX single-quote.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The argv that runs `commands` in order in one call, [`BATCH_SEPARATOR`] between their outputs.
fn batch_args<'a>(commands: &[&[&'a str]]) -> Vec<&'a str> {
    commands.join(&[";", "display-message", "-p", BATCH_SEPARATOR, ";"][..])
}

fn split_batch_output(stdout: &str, separator: &str, expected: usize) -> Vec<String> {
    let mut sections = Vec::with_capacity(expected);
    sections.push(String::new());
    for line in stdout.lines() {
        if line == separator {
            sections.push(String::new());
        } else if let Some(current) = sections.last_mut() {
            current.push_str(line);
            current.push('\n');
        }
    }
    sections.resize(expected, String::new());
    sections
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outer_client_walks_up_nested_attachments() {
        let clients = "/dev/ttys001\t/dev/ttys001\tViews\t100\n\
                       /dev/ttys002\t/dev/ttys002\tinner\t200\n\
                       /dev/ttys003\t/dev/ttys003\tdeep\t300\n\
                       /dev/ttys004\t/dev/ttys004\tViews\t50\n";
        let panes = "/dev/ttys002\tViews\n/dev/ttys003\tinner\n/dev/ttys009\tdeep\n";
        assert_eq!(
            walk_to_outer_client(clients, panes, "/dev/ttys003"),
            Some(("/dev/ttys001".to_owned(), "Views".to_owned()))
        );
        assert_eq!(
            walk_to_outer_client(clients, panes, "/dev/ttys001"),
            Some(("/dev/ttys001".to_owned(), "Views".to_owned()))
        );
        let orphan = "/dev/ttys003\t/dev/ttys003\tdeep\t300\n";
        assert_eq!(walk_to_outer_client(orphan, panes, "/dev/ttys003"), None);
        assert_eq!(walk_to_outer_client(clients, panes, "/dev/ttys404"), None);
        let looped = "/dev/ttys005\tViews\n";
        let self_hosted = "/dev/ttys005\t/dev/ttys005\tViews\t1\n";
        assert_eq!(
            walk_to_outer_client(self_hosted, looped, "/dev/ttys005"),
            None
        );
    }

    #[test]
    fn outer_client_with_pane_tracks_outer_hosting_pane() {
        let clients = "/dev/ttys001\t/dev/ttys001\tViews\t100\n\
                       /dev/ttys002\t/dev/ttys002\tinner\t200\n\
                       /dev/ttys003\t/dev/ttys003\tworker@vps\t300\n";
        let panes = "/dev/ttys002\tViews\t%1\n\
                     /dev/ttys003\tinner\t%5\n\
                     /dev/ttys009\tworker@vps\t%9\n";
        assert_eq!(
            walk_to_outer_client_with_pane(clients, panes, "/dev/ttys001"),
            Some(OuterClient {
                client: "/dev/ttys001".to_owned(),
                session: "Views".to_owned(),
                hosting_pane: None,
            })
        );
        assert_eq!(
            walk_to_outer_client_with_pane(clients, panes, "/dev/ttys002"),
            Some(OuterClient {
                client: "/dev/ttys001".to_owned(),
                session: "Views".to_owned(),
                hosting_pane: Some("%1".to_owned()),
            })
        );
        assert_eq!(
            walk_to_outer_client_with_pane(clients, panes, "/dev/ttys003"),
            Some(OuterClient {
                client: "/dev/ttys001".to_owned(),
                session: "Views".to_owned(),
                hosting_pane: Some("%1".to_owned()),
            })
        );
    }

    #[test]
    fn attach_into_protects_remote_proxy_and_self_nesting() {
        let (_directory, ui) = scratch_ui();
        if ui
            .run(&["new-session", "-d", "-s", "worker@vps", "sleep", "60"])
            .is_err()
        {
            eprintln!("tmux not available; skipping");
            return;
        }
        ui.set_session_option("worker@vps", VIEW_OPTION, "1")
            .unwrap();
        ui.set_session_option("worker@vps", KIND_OPTION, ViewKind::Remote.as_str())
            .unwrap();
        ui.run(&["new-session", "-d", "-s", "home", "sleep", "60"])
            .unwrap();
        let remote_pane = ui
            .display_message("#{pane_id}", Some("=worker@vps:"))
            .unwrap();
        let home_pane = ui.display_message("#{pane_id}", Some("=home:")).unwrap();

        let remote_error = ui.attach_into(&remote_pane, "home").unwrap_err();
        let self_error = ui.attach_into(&home_pane, "home").unwrap_err();
        ui.quiet(&["kill-server"]);

        assert!(
            remote_error.contains("remote agent's own pane"),
            "{remote_error}"
        );
        assert!(self_error.contains("its own pane"), "{self_error}");
    }

    #[test]
    fn a_session_is_attached_while_a_client_is_on_it() {
        let (_directory, ui) = scratch_ui();
        if ui
            .run(&["new-session", "-d", "-s", "watched", "sleep", "60"])
            .is_err()
        {
            eprintln!("tmux not available; skipping");
            return;
        }
        let before = ui.session_attached("watched");
        // A terminal client, as a view's pane or a popup is.
        let attach = ui.nest_attach_only_command("=watched");
        ui.run(&["new-session", "-d", "-s", "screen", &attach])
            .unwrap();
        let listed = (0..50).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            ui.attached_sessions().contains("watched")
        });
        let while_attached = ui.session_attached("watched");
        // The target is exact: the start of a name is not that session.
        let prefix = ui.session_attached("watch");
        ui.quiet(&["kill-server"]);

        assert!(listed, "the client never attached");
        assert!(!before);
        assert!(while_attached);
        assert!(!prefix);
    }

    #[test]
    fn the_popup_attach_names_the_core_socket() {
        assert_eq!(
            popup_attach_command("/tmp/s p/tmux.sock", "plan-md"),
            "TMUX= tmux -S '/tmp/s p/tmux.sock' attach -t 'plan-md'"
        );
    }

    #[test]
    fn popups_are_centred_and_run_the_command_last() {
        let area = PopupArea {
            columns: 80,
            rows: 19,
            status: 1,
            client_pid: 123,
        };
        let popup = popup_args(area, "/dev/ttys1", "40", "30", "C", &["-E", "cmd"]).unwrap();
        let args = popup.args();
        assert!(args.ends_with(&[
            "display-popup",
            "-c",
            "/dev/ttys1",
            "-w",
            "40",
            "-h",
            "19",
            "-y",
            "19",
            "-E",
            "cmd"
        ]));
    }

    /// A `Ui` on a tmux server of its own, which lives under the returned directory.
    fn scratch_ui() -> (tempfile::TempDir, Ui) {
        let directory = tempfile::Builder::new()
            .prefix("txui")
            .tempdir_in("/tmp")
            .unwrap();
        let conf = directory.path().join("tmux.conf");
        std::fs::write(&conf, "").unwrap();
        let ui = Ui::new(
            directory.path().join("tmux.sock"),
            conf,
            directory.path().join("nvim"),
            directory.path().join("config/nvim/tx.lua"),
        );
        (directory, ui)
    }

    fn ui() -> Ui {
        Ui::new(
            PathBuf::from("/s/tmux.sock"),
            PathBuf::from("/s/tmux.conf"),
            PathBuf::from("/s/data/nvim"),
            PathBuf::from("/s/config/nvim/tx.lua"),
        )
    }

    /// The variables a call is made without.
    fn removed(command: &Command) -> Vec<&str> {
        let mut names: Vec<&str> = command
            .get_envs()
            .map(|(name, value)| {
                assert_eq!(value, None, "{name:?} is set, not removed");
                name.to_str().unwrap()
            })
            .collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn no_call_inherits_the_variables_given_to_this_process() {
        // Nothing was given: only the variable that would list them is kept from tmux.
        assert_eq!(
            removed(&ui().command(&["list-sessions"])),
            [PLUGIN_GIVEN_ENV]
        );
        // A Ui of a core holds what the core was told was given to this process.
        let dir = tempfile::Builder::new()
            .prefix("tx")
            .tempdir_in("/tmp")
            .unwrap();
        let config = tx_core::CoreConfig::new(tx_core::Directories::under(dir.path()))
            .given(["TX_PLUGIN_ID", "TX_DATA_DIR"]);
        let core = TxCore::open(config).unwrap();
        assert_eq!(
            removed(&Ui::from_core(&core).command(&["new-session"])),
            ["TX_DATA_DIR", "TX_PLUGIN_GIVEN", "TX_PLUGIN_ID"]
        );
    }

    fn loc(host: &str, window_index: &str, pane_id: &str, pane_index: &str) -> Location {
        Location {
            host: host.to_owned(),
            window_index: window_index.to_owned(),
            window_name: "w".to_owned(),
            pane_id: pane_id.to_owned(),
            pane_index: pane_index.to_owned(),
        }
    }

    #[test]
    fn argv_is_bound_to_socket_and_conf() {
        assert_eq!(
            ui().argv(&["list-sessions", "-F", "#S"]),
            [
                "-S",
                "/s/tmux.sock",
                "-f",
                "/s/tmux.conf",
                "list-sessions",
                "-F",
                "#S"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn join_matches_client_tty_to_pane_tty() {
        let clients = "/dev/ttys1\tinner\n/dev/ttys9\tV\n";
        let panes = "/dev/ttys1\tV\t2\tmain\t%7\t1\n\
                     /dev/ttys5\tV\t0\tother\t%1\t0\n\
                     /dev/ttys6\tW\t0\tx\t%2\t0\n";
        assert_eq!(
            parse_attachment_join(clients, panes),
            vec![(
                "inner".to_owned(),
                Location {
                    host: "V".to_owned(),
                    window_index: "2".to_owned(),
                    window_name: "main".to_owned(),
                    pane_id: "%7".to_owned(),
                    pane_index: "1".to_owned(),
                }
            )]
        );
    }

    #[test]
    fn join_skips_self_hosting() {
        let clients = "/dev/ttys1\tV\n";
        let panes = "/dev/ttys1\tV\t0\tw\t%1\t0\n";
        assert!(parse_attachment_join(clients, panes).is_empty());
    }

    #[test]
    fn join_ignores_malformed_lines() {
        let clients = "notab\n\tempty\n/dev/ttys3\t\n/dev/ttys1\tinner\n";
        let panes = "short\tline\n\
                     /dev/ttys3\tV\t0\tw\t%3\t2\n\
                     /dev/ttys1\tV\t0\tw\t%1\t0\n\
                     /dev/ttys1\tV\t0\tw\t%1\t0\textra\n";
        assert_eq!(
            parse_attachment_join(clients, panes),
            vec![("inner".to_owned(), loc("V", "0", "%1", "0"))]
        );
    }

    #[test]
    fn attachment_map_orders_by_host_window_pane() {
        let join = vec![
            ("s".to_owned(), loc("B", "0", "%1", "0")),
            ("s".to_owned(), loc("A", "10", "%2", "0")),
            ("s".to_owned(), loc("A", "9", "%3", "2")),
            ("s".to_owned(), loc("A", "9", "%4", "10")),
            ("t".to_owned(), loc("A", "0", "%5", "0")),
        ];
        let map = group_attachments(join);
        assert_eq!(map.len(), 2);
        assert_eq!(map[0].0, "s");
        let order: Vec<&str> = map[0].1.iter().map(|l| l.pane_id.as_str()).collect();
        assert_eq!(order, ["%3", "%4", "%2", "%1"]);
        assert_eq!(map[1].0, "t");
    }

    #[test]
    fn shell_quote_wraps_and_escapes() {
        assert_eq!(shell_quote("a'b"), r"'a'\''b'");
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn inside_requires_matching_socket() {
        let ui = ui();
        assert!(ui.inside_with(Some("/s/tmux.sock,123,0")));
        assert!(!ui.inside_with(Some("/other/tmux.sock,123,0")));
        assert!(!ui.inside_with(Some("")));
        assert!(!ui.inside_with(None));
    }

    #[test]
    fn run_shell_background_runs_the_command_verbatim() {
        let (dir, ui) = scratch_ui();
        if ui.run(&["new-session", "-d", "-s", "t"]).is_err() {
            eprintln!("tmux not available; skipping");
            return;
        }
        let out = dir.path().join("out");
        let command = format!(
            "printf %s {} > {}",
            shell_quote("a#S#{pane_id}##b#[fg=red]c"),
            out.display()
        );
        let result = ui.run_shell_background(&command);
        let mut text = String::new();
        for _ in 0..50 {
            text = std::fs::read_to_string(&out).unwrap_or_default();
            if !text.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        ui.quiet(&["kill-server"]);
        result.unwrap();
        assert_eq!(text, "a#S#{pane_id}##b#[fg=red]c");
    }

    #[test]
    fn nest_attach_command_quotes_socket_and_target() {
        assert_eq!(
            ui().nest_attach_command("it's"),
            r#"bash -c 'set -m; TMUX= tmux -S '\''/s/tmux.sock'\'' attach -t '\''it'\''\'\'''\''s'\''; exec ${SHELL:-zsh}'"#
        );
    }

    #[test]
    fn nest_attach_only_command_has_no_trailing_shell() {
        assert_eq!(
            ui().nest_attach_only_command("$3"),
            r#"bash -c 'set -m; TMUX= exec tmux -S '\''/s/tmux.sock'\'' attach -t '\''$3'\'''"#
        );
    }

    #[test]
    fn split_batch_output_preserves_empty_sections() {
        assert_eq!(
            split_batch_output("__SEP__\na\nb\n__SEP__\n", "__SEP__", 3),
            vec!["", "a\nb\n", ""]
        );
        assert_eq!(
            split_batch_output("x\n__SEP__\n", "__SEP__", 2),
            vec!["x\n", ""]
        );
    }
}
