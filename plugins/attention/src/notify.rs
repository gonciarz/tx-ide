//! Telling the operator: a line on the terminal's status line, a desktop notification, the bell.
//! A desktop notification is the terminal's own (OSC 9), written to the terminal client's tty,
//! past tmux: no helper program, and it reaches the operator's terminal over ssh too, where the
//! desktop the server was started from is not the one they look at. When no attached terminal is
//! known to show one, a server started in a Linux desktop session (Wayland or X11) with
//! `notify-send` (libnotify) has the desktop show it; elsewhere there is none. `settings.command`,
//! the operator's own notifier, replaces the built-in delivery for any terminal.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::process::{Command, Stdio};

use tx_client::tmux::Ui;

use crate::marks::Need;

const CLIENTS_FORMAT: &str = "#{?client_tty,#{client_name}\t#{client_tty}\t#{client_termtype},}";
const MESSAGE_MILLISECONDS: &str = "5000";
/// libnotify's sender of a desktop notification, and the name it is shown under.
const NOTIFY_SEND: &str = "notify-send";
const APP_NAME: &str = "tx-ide";
/// The start of `#{client_termtype}` for the terminals that show an OSC 9 notification.
const OSC9_TERMINALS: [&str; 3] = ["iTerm2", "ghostty", "WezTerm"];

/// A client that is a terminal, not a nested attach in one of the server's panes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Terminal {
    pub client: String,
    pub tty: String,
    /// What the terminal answered when tmux asked its name and version; empty when it did not.
    pub kind: String,
}

impl Terminal {
    fn shows_osc9(&self) -> bool {
        OSC9_TERMINALS
            .iter()
            .any(|known| self.kind.starts_with(known))
    }
}

/// The clients of a `CLIENTS_FORMAT` listing whose tty is not one of `panes` (`#{pane_tty}` per
/// line): a nested attach runs in a pane, a terminal does not.
pub fn parse_terminals(clients: &str, panes: &str) -> Vec<Terminal> {
    let panes: Vec<&str> = panes.lines().collect();
    clients
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\t');
            Some((fields.next()?, fields.next()?, fields.next()?))
        })
        .filter(|(_, tty, _)| !panes.contains(tty))
        .map(|(client, tty, kind)| Terminal {
            client: client.to_owned(),
            tty: tty.to_owned(),
            kind: kind.to_owned(),
        })
        .collect()
}

pub fn terminals(ui: &Ui) -> Vec<Terminal> {
    let (_, sections) = ui.quiet_batch(&[
        &["list-clients", "-F", CLIENTS_FORMAT],
        &["list-panes", "-a", "-F", "#{pane_tty}"],
    ]);
    parse_terminals(&sections[0], &sections[1])
}

/// What the operator reads; control characters of the name are left out.
pub fn text(name: &str, need: Need) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    match need {
        Need::Waiting => format!("{name} needs you"),
        Need::Finished => format!("{name} finished"),
    }
}

/// `text` on the status line of every terminal, for a few seconds.
pub fn message(ui: &Ui, terminals: &[Terminal], text: &str) {
    // tmux expands the message as a format.
    let text = text.replace('#', "##");
    for terminal in terminals {
        ui.quiet(&[
            "display-message",
            "-c",
            &terminal.client,
            "-d",
            MESSAGE_MILLISECONDS,
            &text,
        ]);
    }
}

fn write_to(tty: &str, bytes: &[u8]) -> io::Result<()> {
    OpenOptions::new().write(true).open(tty)?.write_all(bytes)
}

/// A desktop notification: through every terminal that shows OSC 9, else the desktop's own in a
/// desktop session with `notify-send`.
pub fn desktop(terminals: &[Terminal], text: &str) -> io::Result<()> {
    let on_desktop = desktop_session() && tx_core::program::on_path(NOTIFY_SEND);
    deliver(terminals, text, on_desktop.then_some(notify_send))
}

/// `text` as OSC 9 to every terminal that shows it; `otherwise` when it reached none of them.
fn deliver(
    terminals: &[Terminal],
    text: &str,
    otherwise: Option<impl FnOnce(&str) -> io::Result<()>>,
) -> io::Result<()> {
    let mut shown = false;
    let mut failed = Ok(());
    for terminal in terminals.iter().filter(|terminal| terminal.shows_osc9()) {
        match write_to(&terminal.tty, format!("\x1b]9;{text}\x07").as_bytes()) {
            Ok(()) => shown = true,
            Err(error) => failed = Err(error),
        }
    }
    match otherwise {
        Some(otherwise) if !shown => otherwise(text),
        _ => failed,
    }
}

/// Whether this server was started in a Linux desktop session, Wayland's or X11's. The operator
/// may since have attached over ssh, so a terminal that shows the notification goes first.
/// macOS's own is the terminal's, even with an X server (XQuartz) setting DISPLAY.
fn desktop_session() -> bool {
    !cfg!(target_os = "macos")
        && ["WAYLAND_DISPLAY", "DISPLAY"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|display| !display.is_empty()))
}

/// `notify-send -a tx-ide -- tx <text>`. Not waited for, like the operator's command.
fn notify_send(text: &str) -> io::Result<()> {
    Command::new(NOTIFY_SEND)
        .args(["--app-name", APP_NAME, "--", "tx", text])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

/// The bell of every terminal.
pub fn sound(terminals: &[Terminal]) -> io::Result<()> {
    terminals
        .iter()
        .try_for_each(|terminal| write_to(&terminal.tty, b"\x07"))
}

/// The operator's notifier: `command` run by `sh`, the JSON `payload` and a newline on its
/// standard input. Not waited for.
pub fn command(command: &str, payload: &serde_json::Value) -> io::Result<()> {
    let mut child = Command::new("sh")
        .args(["-c", command])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = child.stdin.take().expect("the input is piped");
    writeln!(input, "{payload}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_in_a_pane_is_not_a_terminal() {
        let clients = "/dev/ttys001\t/dev/ttys001\tiTerm2 3.7.7\n\
                       /dev/ttys009\t/dev/ttys009\ttmux 3.5a\n\
                       /dev/ttys020\t/dev/ttys020\t\n";
        let panes = "/dev/ttys009\n/dev/ttys004\n";
        let terminals = parse_terminals(clients, panes);
        assert_eq!(
            terminals
                .iter()
                .map(|terminal| (terminal.tty.as_str(), terminal.kind.as_str()))
                .collect::<Vec<_>>(),
            [("/dev/ttys001", "iTerm2 3.7.7"), ("/dev/ttys020", "")]
        );
        assert!(terminals[0].shows_osc9());
        assert!(!terminals[1].shows_osc9());
    }

    #[test]
    fn the_desktop_is_asked_only_when_no_terminal_showed_it() {
        let dir = tempfile::tempdir().unwrap();
        let tty = dir.path().join("tty");
        std::fs::write(&tty, "").unwrap();
        let terminal = |kind: &str, tty: &std::path::Path| Terminal {
            client: "client".to_owned(),
            tty: tty.display().to_string(),
            kind: kind.to_owned(),
        };
        let asked = |terminals: &[Terminal]| {
            let mut asked = false;
            let otherwise = |text: &str| {
                assert_eq!(text, "a needs you");
                asked = true;
                Ok(())
            };
            deliver(terminals, "a needs you", Some(otherwise)).unwrap();
            asked
        };
        let shows = terminal("ghostty 1.2.0", &tty);
        let does_not = terminal("foot 1.20", &tty);
        let gone = terminal("ghostty 1.2.0", &dir.path().join("gone"));

        assert!(asked(&[]));
        assert!(asked(std::slice::from_ref(&does_not)));
        assert!(asked(std::slice::from_ref(&gone)), "it reached no terminal");
        assert_eq!(std::fs::read_to_string(&tty).unwrap(), "");
        assert!(!asked(&[does_not, shows]));
        assert_eq!(
            std::fs::read_to_string(&tty).unwrap(),
            "\x1b]9;a needs you\x07"
        );
    }

    #[test]
    fn the_text_names_the_agent_and_drops_control_characters() {
        assert_eq!(text("api", Need::Waiting), "api needs you");
        assert_eq!(text("a\x07pi\x1b", Need::Finished), "api finished");
    }
}
