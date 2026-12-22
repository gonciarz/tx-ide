//! Showing a session on the operator's terminal, for any plugin and the same in every list of
//! agents (f, a, p): focus the pane already showing it, let the operator pick a pane to attach it
//! into (attach-to), or nest-attach it in a full-screen popup. Open, a list's Enter, focuses it
//! too, but a session no pane shows is nested in the caller's pane when that is a host view's
//! shell, else the terminal is switched to it.
//! [`Ui::show_session`] is safe to call from inside the caller's own popup: focus, open and
//! attach-to act at once (attach-to's key table outlives the popup), and the popup is opened from a
//! background `run-shell` that first closes the caller's popup: a client shows one popup at a
//! time, and tmux silently drops a popup asked for while another is up.
//!
//! Attach-to is the key table [`TABLE`] (`plugins/ui/keys/ui.tmux`): h/j/k/l, the arrows, and a click
//! pick a pane, Enter or a pane number attaches there; Esc / q leave.

use crate::tmux::{OuterClient, Ui, popup_args, shell_quote};
use crate::views::HOME_FLOOR_OPTION;

/// Foreground commands of a pane that may be replaced by a nested attach.
pub const HOSTING_COMMANDS: [&str; 6] = ["zsh", "bash", "sh", "fish", "dash", "tmux"];
/// The key table attach-to picks a pane in.
pub const TABLE: &str = "tx-attach-to";
/// Global option: the session attach-to attaches; the table's Enter reads it.
pub const SESSION_OPTION: &str = "@tx-attach-to-session";
/// Attach-to's message, a format; `plugins/ui/keys/ui.tmux` shows the same text after every key.
pub const MESSAGE: &str = "attach #{@tx-attach-to-session}: h/j/k/l, a number attaches, click or Enter confirms, Esc cancels";
/// Seconds [`Ui::show_popup`] gives a caller running in a popup to exit before closing it.
const CALLER_EXIT: &str = "0.05";
/// A session popup fills the usable window.
const POPUP_SIZE: &str = "100%";

/// How a session is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Show {
    /// Move the terminal to the pane already showing it ([`Ui::focus_session`]). With no such
    /// pane nothing moves, and the reason is the error.
    Focus,
    /// Focus it, else open it from the caller's pane ([`Ui::open_session`]).
    Open,
    /// The operator picks a pane, the session is attached there.
    AttachTo,
    /// Nest-attach it in a popup over the terminal.
    Popup,
}

impl Show {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "focus" => Some(Self::Focus),
            "open" => Some(Self::Open),
            "attach-to" => Some(Self::AttachTo),
            "popup" => Some(Self::Popup),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Focus => "focus",
            Self::Open => "open",
            Self::AttachTo => "attach-to",
            Self::Popup => "popup",
        }
    }
}

/// Resolved outer terminal client/view and the pane in that view that [`Ui::open_session`] and
/// [`Ui::start_attach_to`] act on.
struct ViewTarget {
    outer: Option<OuterClient>,
    pane: Option<String>,
}

impl Ui {
    /// Show `session` on the terminal `client` (possibly a nested client) is shown on. `pane` is
    /// where the caller was opened: the pane open may nest into, and attach-to starts on (else
    /// the terminal's current one). `Err` is the reason, for the user.
    pub fn show_session(
        &self,
        client: &str,
        show: Show,
        session: &str,
        pane: Option<&str>,
    ) -> Result<(), String> {
        match show {
            Show::Focus => self.focus_session(client, session),
            Show::Open => self
                .focus_session(client, session)
                .or_else(|_| self.open_session(client, session, pane)),
            Show::AttachTo => self.start_attach_to(client, session, pane),
            Show::Popup => self.show_popup(client, session, &format!(" {session} ")),
        }
    }

    /// `session`, which no pane of this terminal's reach shows: a nested attach in `pane` (walked
    /// up to its hosting pane in the outer view when `client` or `pane` came from inside a nested
    /// session) when that is a host view's shell, nested client, or home floor pane and `session`
    /// is not such a view itself; else the terminal switched to `session`.
    pub fn open_session(
        &self,
        client: &str,
        session: &str,
        pane: Option<&str>,
    ) -> Result<(), String> {
        let view = self.resolve_view_target(client, pane);
        if let Some(pane) = view
            .pane
            .as_deref()
            .filter(|pane| self.takes_nested_attach(pane, session))
        {
            return self.attach_into(pane, session);
        }
        let outer = view
            .outer
            .ok_or_else(|| "no terminal client".to_owned())?;
        self.run(&[
            "switch-client",
            "-c",
            &outer.client,
            "-t",
            &format!("={session}"),
        ])
        .map(drop)
        .map_err(|error| error.to_string())
    }

    /// Resolves `(client, pane)` to the outer terminal client/view and the pane inside that view.
    /// When the caller ran inside a nested session (so `client` is nested or `pane` belongs to an
    /// inner session), walks up to the hosting pane in the outer view rather than inspecting the
    /// inner session's own pane.
    fn resolve_view_target(&self, client: &str, pane: Option<&str>) -> ViewTarget {
        let Some(outer) = self.resolve_outer_client(client) else {
            return ViewTarget {
                outer: None,
                pane: pane.map(str::to_owned),
            };
        };
        let resolved_pane = match pane {
            Some(given) => match self.display_message("#S", Some(given)) {
                Some(session) if session == outer.session => Some(given.to_owned()),
                Some(session) => outer
                    .hosting_pane
                    .clone()
                    .or_else(|| self.hosting_pane_in(&outer.session, &session)),
                None => outer.hosting_pane.clone(),
            },
            None => outer.hosting_pane.clone(),
        };
        ViewTarget {
            outer: Some(outer),
            pane: resolved_pane,
        }
    }

    /// The pane of `outer_session` that shows `inner_session`, directly or through sessions nested
    /// in each other.
    pub(crate) fn hosting_pane_in(&self, outer_session: &str, inner_session: &str) -> Option<String> {
        let attachments = self.attachment_join();
        let mut sessions = vec![inner_session];
        let mut index = 0;
        while let Some(&current) = sessions.get(index) {
            for (_, location) in attachments.iter().filter(|(inner, _)| inner == current) {
                if location.host == outer_session {
                    return Some(location.pane_id.clone());
                }
                if !sessions.contains(&location.host.as_str()) {
                    sessions.push(&location.host);
                }
            }
            index += 1;
        }
        None
    }

    /// `pane` may be replaced by a nested attach of `session`: its session is a view that hosts
    /// nested attaches, `session` is not such a view, and the pane is the home floor or runs a
    /// shell / nested client. Never an agent's own pane, never an editor.
    fn takes_nested_attach(&self, pane: &str, session: &str) -> bool {
        let hosting_view = self
            .display_message("#S", Some(pane))
            .is_some_and(|host| self.hosts_nested_attaches(&host));
        if !hosting_view || self.hosts_nested_attaches(session) {
            return false;
        }
        if self.pane_option(pane, HOME_FLOOR_OPTION).is_some() {
            return true;
        }
        let command = self.display_message("#{pane_current_command}", Some(pane));
        command.is_some_and(|command| HOSTING_COMMANDS.contains(&command.as_str()))
    }

    fn outer_or_err(&self, client: &str) -> Result<(String, String), String> {
        self.outer_client(client)
            .ok_or_else(|| "no terminal client".to_owned())
    }

    /// Attach-to: the terminal's next keys pick the pane `session` is attached into.
    fn start_attach_to(
        &self,
        client: &str,
        session: &str,
        pane: Option<&str>,
    ) -> Result<(), String> {
        let view = self.resolve_view_target(client, pane);
        let outer = view
            .outer
            .ok_or_else(|| "no terminal client".to_owned())?;
        let window = match view.pane {
            Some(pane) => {
                self.select_window(&pane);
                self.select_pane(&pane);
                pane
            }
            None => format!("={}:", outer.session),
        };
        let border = self
            .quiet(&["show-option", "-gv", "@tx-picking-style"])
            .1
            .trim()
            .to_owned();
        self.run(&[
            "set-option",
            "-w",
            "-t",
            &window,
            "pane-active-border-style",
            &border,
        ])
        // On the terminal's own session, so two screens picking at once keep their own target.
        .and_then(|_| {
            self.run(&[
                "set-option",
                "-t",
                &format!("={}:", outer.session),
                SESSION_OPTION,
                session,
            ])
        })
        .and_then(|_| {
            self.run(&["switch-client", "-c", &outer.client, "-T", TABLE])
        })
        .and_then(|_| {
            // Without a target the format reads the caller's session, not the terminal's.
            self.run(&[
                "display-message",
                "-c",
                &outer.client,
                "-t",
                &format!("={}:", outer.session),
                "-d",
                "0",
                MESSAGE,
            ])
        })
        .map(drop)
        .map_err(|error| error.to_string())
    }

    /// `session` in a popup over the terminal `client` is shown on, titled `title` (a tmux
    /// format), opened from a background `run-shell`. That gives the caller [`CALLER_EXIT`] to
    /// finish, then closes any popup still up on the terminal (the caller's own: tmux drops a
    /// popup asked for while another is up); its footer says how to leave, and goes with the
    /// popup. [`Show::Popup`]
    /// titled with something other than the session's name.
    pub fn show_popup(&self, client: &str, session: &str, title: &str) -> Result<(), String> {
        let (outer, _) = self.outer_or_err(client)?;
        let prefix = self
            .quiet(&["show-option", "-gv", "prefix"])
            .1
            .trim()
            .to_owned();
        let footer = format!(" #[bold]{prefix} d#[nobold,dim] close, the session keeps running");
        let target = format!("={session}:");
        let shown = format!("={session}");
        let area = self.popup_area(&outer).ok_or("no terminal client")?;
        let attach = crate::tmux::popup_attach_command(&self.socket_text(), &shown);
        let title = crate::theme::popup_title(title);
        let popup = popup_args(
            area,
            &outer,
            POPUP_SIZE,
            POPUP_SIZE,
            "C",
            &["-E", "-T", &title, &attach],
        )
        .map_err(|error| error.to_string())?;
        let options = [
            ("status", "on".to_owned()),
            ("status-style", "bg=default,fg=default".to_owned()),
            ("status-format[0]", footer),
        ];
        for (option, value) in &options {
            self.run(&["set-option", "-t", &target, option, value])
                .map_err(|error| error.to_string())?;
        }
        let mut script = vec![
            format!("sleep {CALLER_EXIT}"),
            self.shell_command(&["display-popup", "-C", "-c", &outer]),
            self.shell_command(&popup.args()),
        ];
        if let Some(cleanup) = popup.cleanup() {
            script.push(self.shell_command(&cleanup));
        }
        // The whole `status-format` array: unsetting only `[0]` blanks the global status line.
        for option in ["status", "status-style", "status-format"] {
            script.push(self.shell_command(&["set-option", "-u", "-t", &target, option]));
        }
        self.run_shell_background(&script.join("; "))
            .map_err(|error| error.to_string())
    }

    /// Runs `command` in a background `run-shell` after giving a caller inside a popup
    /// [`CALLER_EXIT`] to finish and closing any popup still open on the terminal client.
    pub fn run_after_popup(&self, client: &str, command: &str) -> Result<(), String> {
        let target = self
            .outer_client(client)
            .map(|(outer, _)| outer)
            .unwrap_or_else(|| client.to_owned());
        let script = [
            format!("sleep {CALLER_EXIT}"),
            self.shell_command(&["display-popup", "-C", "-c", &target]),
            command.to_owned(),
        ]
        .join("; ");
        self.run_shell_background(&script)
            .map_err(|error| error.to_string())
    }

    /// `tmux -S <socket> -f <conf> <args>` as one shell command.
    fn shell_command(&self, args: &[&str]) -> String {
        std::iter::once("tmux".to_owned())
            .chain(
                self.argv(args)
                    .iter()
                    .map(|word| shell_quote(&word.to_string_lossy())),
            )
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAGMENT: &str = include_str!("../../plugins/ui/keys/ui.tmux");

    #[test]
    fn modes_round_trip() {
        for show in [Show::Focus, Show::Open, Show::AttachTo, Show::Popup] {
            assert_eq!(Show::parse(show.name()), Some(show));
        }
        assert_eq!(Show::parse("attach"), None);
    }

    #[test]
    fn the_fragment_binds_the_table_and_shows_the_same_message() {
        assert!(FRAGMENT.contains(MESSAGE));
        assert!(FRAGMENT.contains(&format!("bind -T {TABLE} Enter")));
        assert!(FRAGMENT.contains(&format!("bind -T {TABLE} Any")));
        assert!(FRAGMENT.contains(&format!("# unset: {SESSION_OPTION}")));
    }

    #[test]
    fn open_session_nests_into_home_floor_pane_without_trailing_shell() {
        let directory = tempfile::Builder::new()
            .prefix("txfl")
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
        if ui
            .run(&["new-session", "-d", "-s", "home", "sleep", "60"])
            .is_err()
        {
            eprintln!("tmux not available; skipping");
            return;
        }
        ui.set_session_option("home", crate::views::VIEW_OPTION, "1")
            .unwrap();
        ui.set_session_option("home", crate::views::KIND_OPTION, "home")
            .unwrap();
        ui.run(&["new-session", "-d", "-s", "target@vps", "sleep", "60"])
            .unwrap();
        let floor_pane = ui.display_message("#{pane_id}", Some("=home:")).unwrap();
        ui.run(&["set-option", "-p", "-t", &floor_pane, HOME_FLOOR_OPTION, "1"])
            .unwrap();

        let result = ui.open_session("no-client", "target@vps", Some(&floor_pane));
        let start_command = ui
            .display_message("#{pane_start_command}", Some(&floor_pane))
            .unwrap_or_default();
        ui.quiet(&["kill-server"]);

        result.unwrap();
        assert!(
            start_command.contains("exec tmux") && start_command.contains("=target@vps"),
            "{start_command}"
        );
    }
}
