//! Screen numbering and focus across attached terminal windows.

use std::collections::HashSet;

use tx_client::tmux::Ui;
use tx_core::{TxCore, Verb, VerbError, VerbIo};

use super::{Direction, OuterClient, PlatformBackend, Screen, TmuxSnapshot, WindowQuery};

const SCREENS_OPTION: &str = "@tx-screens";
const ACCESSIBILITY_HINT: &str =
    "screen jump needs macOS Accessibility permission — grant in System Settings";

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
                    run_hop(
                        &ui,
                        &backend,
                        direction,
                        pane,
                        client.first().map(String::as_str),
                    );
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
