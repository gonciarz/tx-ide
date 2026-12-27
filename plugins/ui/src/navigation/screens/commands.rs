//! Screen numbering and focus across attached terminal windows.

use std::collections::HashSet;
use std::process::{Command, Stdio};

use serde_json::Value;
use tx_client::tmux::Ui;
use tx_core::{TxCore, Verb, VerbError, VerbIo};

use super::{Direction, OuterClient, PlatformBackend, Screen, TmuxSnapshot, WindowQuery};

const SCREENS_OPTION: &str = "@tx-screens";
const UI_PLUGIN_ID: &str = "ui";
const HOP_SETTING: &str = "screen_hop";
const ACCESSIBILITY_HINT: &str =
    "screen jump needs macOS Accessibility permission — grant in System Settings";
/// Each compositor's command for focusing the screen to the left, and to the right.
const NIRI_HOP: [&str; 2] = [
    "niri msg action focus-monitor-left",
    "niri msg action focus-monitor-right",
];
const HYPRLAND_HOP: [&str; 2] = [
    "hyprctl dispatch focusmonitor l",
    "hyprctl dispatch focusmonitor r",
];
const SWAY_HOP: [&str; 2] = ["swaymsg focus output left", "swaymsg focus output right"];
/// KWin's global shortcuts, invoked over D-Bus.
const KWIN_HOP: [&str; 2] = [
    concat!(
        "gdbus call --session --dest org.kde.kglobalaccel --object-path /component/kwin ",
        "--method org.kde.kglobalaccel.Component.invokeShortcut 'Switch to Screen to the Left'"
    ),
    concat!(
        "gdbus call --session --dest org.kde.kglobalaccel --object-path /component/kwin ",
        "--method org.kde.kglobalaccel.Component.invokeShortcut 'Switch to Screen to the Right'"
    ),
];
pub enum ScreenCommand {
    RefreshTags,
    FocusAdjacent,
    Legacy,
}

impl Verb for ScreenCommand {
    fn name(&self) -> &'static str {
        match self {
            Self::RefreshTags => "_refresh-screen-tags",
            Self::FocusAdjacent => "_focus-adjacent-screen",
            Self::Legacy => "_screen",
        }
    }

    fn usage(&self) -> &'static str {
        match self {
            Self::RefreshTags => {
                "_refresh-screen-tags   number attached terminal windows (internal)"
            }
            Self::FocusAdjacent => {
                "_focus-adjacent-screen {L|R} <pane> [<client_tty>]   focus the next terminal window (internal)"
            }
            Self::Legacy => {
                "_screen tag | hop {L|R} <pane> [<client_tty>]   number or focus screens across terminal windows (internal)"
            }
        }
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        if let (Self::Legacy, [command, rest @ ..]) = (self, argv) {
            match command.as_str() {
                "tag" => return Self::RefreshTags.run(core, io, rest),
                "hop" => return Self::FocusAdjacent.run(core, io, rest),
                _ => {}
            }
        }
        let ui = Ui::from_core(core);
        let backend = super::default_backend();
        match (self, argv) {
            (Self::RefreshTags, []) => run_tag(&ui, &backend),
            (Self::FocusAdjacent, [direction, pane, client @ ..]) if client.len() <= 1 => {
                if let Some(direction) = Direction::parse(direction) {
                    let client = client.first().map(String::as_str);
                    let own = hop_command(core.plugin_settings(UI_PLUGIN_ID), direction);
                    let hop = own.or_else(|| {
                        desktop_hop(&|name| std::env::var(name).ok(), direction).map(str::to_owned)
                    });
                    match hop {
                        Some(command) => run_hop_command(&ui, &command, client),
                        None => run_hop(&ui, &backend, direction, pane, client),
                    }
                }
            }
            _ => {
                writeln!(io.stderr, "usage: tx {}", self.usage())
                    .map_err(|error| VerbError::Failed(error.to_string()))?;
                return Ok(2);
            }
        }
        Ok(0)
    }
}

/// `plugins.ui.settings.screen_hop.{left,right}`: the operator's own command for a hop that way,
/// a shell line. Set, it replaces the built-in hop (macOS) and the desktop's own command (Wayland:
/// [`desktop_hop`]); it is how a hop reaches the next screen on any other desktop (a script of
/// one's own).
fn hop_command(settings: Option<&Value>, direction: Direction) -> Option<String> {
    let key = match direction {
        Direction::Left => "left",
        Direction::Right => "right",
    };
    let line = settings?.get(HOP_SETTING)?.get(key)?.as_str()?.trim();
    (!line.is_empty()).then(|| line.to_owned())
}

/// The desktop's own command for a hop, where the operator set none: in a Wayland session, the
/// compositor's command for focusing the screen beside the focused one. sway, Hyprland and niri
/// are told by their sockets, KDE by `XDG_CURRENT_DESKTOP`. GNOME has no such command: there, as
/// on any other desktop, a hop is the operator's `screen_hop`.
fn desktop_hop(env: &dyn Fn(&str) -> Option<String>, direction: Direction) -> Option<&'static str> {
    let set = |name: &str| env(name).is_some_and(|value| !value.is_empty());
    if !set("WAYLAND_DISPLAY") {
        return None;
    }
    let current = env("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let desktop = |name: &str| {
        current
            .split(':')
            .any(|entry| entry.eq_ignore_ascii_case(name))
    };
    let [left, right] = if set("NIRI_SOCKET") {
        NIRI_HOP
    } else if set("HYPRLAND_INSTANCE_SIGNATURE") {
        HYPRLAND_HOP
    } else if set("SWAYSOCK") {
        SWAY_HOP
    } else if desktop("KDE") {
        KWIN_HOP
    } else {
        return None;
    };
    Some(match direction {
        Direction::Left => left,
        Direction::Right => right,
    })
}

/// Runs a hop command through `sh`; a failure is said on the client's status line.
fn run_hop_command(ui: &Ui, command: &str, client_tty: Option<&str>) {
    let failure = match Command::new("sh")
        .args(["-c", command])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(output) if output.status.success() => return,
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            match stderr.lines().find(|line| !line.trim().is_empty()) {
                Some(line) => format!("screen hop: {command}: {}: {}", output.status, line.trim()),
                None => format!("screen hop: {command}: {}", output.status),
            }
        }
        Err(error) => format!("screen hop: sh: {error}"),
    };
    match client_tty {
        Some(client) => ui.display_status(client, &failure),
        None => eprintln!("{failure}"),
    }
}

fn fetch_snapshot(ui: &Ui) -> Option<TmuxSnapshot> {
    let (ok, output) = ui.quiet(&[
        "display-message",
        "-p",
        "S\t#{pid}\t#{@tx-mark}\t#{@tx-screens}",
        ";",
        "list-clients",
        "-F",
        "C\t#{client_tty}\t#{client_pid}\t#{session_id}\t#{session_name}\t#{client_flags}",
        ";",
        "list-panes",
        "-a",
        "-F",
        "P\t#{pane_tty}\t#{pane_id}\t#{session_id}",
    ]);
    if !ok {
        return None;
    }
    Some(super::parse_tmux_snapshot(&output))
}

fn query_screens<B: PlatformBackend>(
    snapshot: &TmuxSnapshot,
    clients: &[OuterClient],
    backend: &B,
) -> Option<Vec<Screen<B::Handle>>> {
    let application_pids: Vec<u32> = clients
        .iter()
        .map(|client| client.application_pid)
        .collect();
    let unique_pids: HashSet<u32> = application_pids.iter().copied().collect();
    let distinct_applications = unique_pids.len() == clients.len();

    match backend.list_windows(&application_pids, distinct_applications) {
        WindowQuery::Windows(windows) => Some(super::match_and_order_screens(
            clients,
            windows,
            &snapshot.mark,
        )),
        WindowQuery::PermissionRequired => None,
    }
}

fn write_tags_if_changed<H>(ui: &Ui, snapshot: &TmuxSnapshot, screens: &[Screen<H>]) {
    let next_tags = super::format_screen_tags(screens);
    if next_tags != snapshot.current_tags {
        ui.quiet(&["set-option", "-g", SCREENS_OPTION, &next_tags]);
    }
}

fn run_tag<B: PlatformBackend>(ui: &Ui, backend: &B) {
    let Some(snapshot) = fetch_snapshot(ui) else {
        return;
    };
    let clients = super::outer_clients(&snapshot, backend);
    if clients.len() < 2 {
        write_tags_if_changed::<B::Handle>(ui, &snapshot, &[]);
        return;
    }
    if let Some(screens) = query_screens(&snapshot, &clients, backend) {
        write_tags_if_changed(ui, &snapshot, &screens);
    }
}

fn run_hop<B: PlatformBackend>(
    ui: &Ui,
    backend: &B,
    direction: Direction,
    pane: &str,
    client_tty: Option<&str>,
) {
    let Some(snapshot) = fetch_snapshot(ui) else {
        return;
    };
    let Some(session_id) = snapshot.pane_sessions.get(pane) else {
        return;
    };
    let clients = super::outer_clients(&snapshot, backend);
    let Some(own_client) = super::resolve_origin_client(&clients, session_id, client_tty) else {
        return;
    };
    if clients.len() < 2 {
        write_tags_if_changed::<B::Handle>(ui, &snapshot, &[]);
        return;
    }
    let Some(screens) = query_screens(&snapshot, &clients, backend) else {
        backend.prompt_permission();
        ui.display_status(&own_client.tty, ACCESSIBILITY_HINT);
        return;
    };
    if let Some(target) = super::neighbor_screen(&screens, &own_client.tty, direction) {
        backend.focus(target);
    }
    write_tags_if_changed(ui, &snapshot, &screens);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_hop_command_is_the_line_set_for_its_direction() {
        let settings = json!({"screen_hop": {"left": "  swaymsg focus output left ", "right": ""}});
        assert_eq!(
            hop_command(Some(&settings), Direction::Left).as_deref(),
            Some("swaymsg focus output left")
        );
        assert_eq!(hop_command(Some(&settings), Direction::Right), None);
        assert_eq!(
            hop_command(Some(&json!({"screen_hop": null})), Direction::Left),
            None
        );
        assert_eq!(hop_command(Some(&json!({})), Direction::Left), None);
        assert_eq!(hop_command(None, Direction::Left), None);
    }

    /// `desktop_hop` in a session with these variables.
    fn hop_in(variables: &[(&str, &str)], direction: Direction) -> Option<&'static str> {
        let env = |name: &str| {
            variables
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        };
        desktop_hop(&env, direction)
    }

    #[test]
    fn a_wayland_compositor_hops_with_its_own_command() {
        let wayland = ("WAYLAND_DISPLAY", "wayland-1");
        let line = hop_in;
        assert_eq!(
            line(&[wayland, ("SWAYSOCK", "/run/sway.sock")], Direction::Left),
            Some("swaymsg focus output left")
        );
        assert_eq!(
            line(
                &[wayland, ("HYPRLAND_INSTANCE_SIGNATURE", "x")],
                Direction::Right
            ),
            Some("hyprctl dispatch focusmonitor r")
        );
        // niri sets XDG_CURRENT_DESKTOP to niri; its socket is what tells it apart all the same.
        assert_eq!(
            line(
                &[
                    wayland,
                    ("NIRI_SOCKET", "/run/niri.sock"),
                    ("XDG_CURRENT_DESKTOP", "niri")
                ],
                Direction::Left
            ),
            Some("niri msg action focus-monitor-left")
        );
        let kde = line(&[wayland, ("XDG_CURRENT_DESKTOP", "KDE")], Direction::Right).unwrap();
        assert!(
            kde.ends_with("invokeShortcut 'Switch to Screen to the Right'"),
            "{kde}"
        );
    }

    #[test]
    fn without_wayland_or_a_known_desktop_there_is_no_desktop_hop() {
        // A server reached over ssh has the desktop's variables only if they were passed on.
        assert_eq!(
            hop_in(&[("SWAYSOCK", "/run/sway.sock")], Direction::Left),
            None
        );
        assert_eq!(
            hop_in(
                &[("WAYLAND_DISPLAY", ""), ("XDG_CURRENT_DESKTOP", "GNOME")],
                Direction::Left
            ),
            None
        );
        assert_eq!(
            hop_in(
                &[
                    ("WAYLAND_DISPLAY", "wayland-0"),
                    ("XDG_CURRENT_DESKTOP", "COSMIC")
                ],
                Direction::Left
            ),
            None
        );
        // GNOME has no command for it.
        assert_eq!(
            hop_in(
                &[
                    ("WAYLAND_DISPLAY", "wayland-0"),
                    ("XDG_CURRENT_DESKTOP", "ubuntu:GNOME")
                ],
                Direction::Left
            ),
            None
        );
        assert_eq!(hop_in(&[], Direction::Right), None);
    }
}
