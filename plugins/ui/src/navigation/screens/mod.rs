//! Terminal-agnostic screen discovery, ordering, and focus switching across displays/windows.
//!
//! A screen is an outer tmux client — one whose `client_tty` is not any pane's `pane_tty` and
//! whose process ancestor chain leads to a GUI terminal application rather than the tmux server
//! itself. Each screen is matched to its terminal window via an invisible zero-width title marker
//! (with visible session-title and single-window fallbacks), ordered left to right by window
//! position, tagged in `@tx-screens`, and focused natively through a [`PlatformBackend`].

pub(super) mod commands;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(target_os = "macos"))]
mod other;

use std::collections::{HashMap, HashSet};

/// Invisible zero-width characters verified at 0.000 pt width in CoreText and preserved verbatim
/// by tmux OSC 0 title escape sequences.
const ZERO_WIDTH_SPACE: char = '\u{200B}';
const ZERO_WIDTH_NON_JOINER: char = '\u{200C}';
const ZERO_WIDTH_JOINER: char = '\u{200D}';
const WORD_JOINER: char = '\u{2060}';

/// Start and end sentinel wrapping an encoded tty digit string inside a window title.
/// None of `DIGIT_CODES` ends with `WORD_JOINER`, so `SENTINEL` cannot occur inside the payload
/// or overlap the closing sentinel.
const SENTINEL: &str = "\u{2060}\u{2060}";

const DIGIT_CODES: [(char, [char; 2]); 10] = [
    ('0', [ZERO_WIDTH_SPACE, ZERO_WIDTH_SPACE]),
    ('1', [ZERO_WIDTH_SPACE, ZERO_WIDTH_NON_JOINER]),
    ('2', [ZERO_WIDTH_SPACE, ZERO_WIDTH_JOINER]),
    ('3', [ZERO_WIDTH_NON_JOINER, ZERO_WIDTH_SPACE]),
    ('4', [ZERO_WIDTH_NON_JOINER, ZERO_WIDTH_NON_JOINER]),
    ('5', [ZERO_WIDTH_NON_JOINER, ZERO_WIDTH_JOINER]),
    ('6', [ZERO_WIDTH_JOINER, ZERO_WIDTH_SPACE]),
    ('7', [ZERO_WIDTH_JOINER, ZERO_WIDTH_NON_JOINER]),
    ('8', [ZERO_WIDTH_JOINER, ZERO_WIDTH_JOINER]),
    ('9', [WORD_JOINER, ZERO_WIDTH_SPACE]),
];

/// Direction of a screen hop at the outermost edge of a screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
}

impl Direction {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "L" => Some(Self::Left),
            "R" => Some(Self::Right),
            _ => None,
        }
    }
}

/// Raw snapshot parsed from a single batched tmux query.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TmuxSnapshot {
    pub server_pid: u32,
    pub mark: String,
    pub current_tags: String,
    pub clients: Vec<TmuxClient>,
    pub pane_ttys: HashSet<String>,
    pub pane_sessions: HashMap<String, String>,
}

/// One client line from `tmux list-clients`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TmuxClient {
    pub tty: String,
    pub pid: u32,
    pub session_id: String,
    pub session_name: String,
    pub focused: bool,
}

/// A tmux client confirmed to be hosted directly by a GUI terminal application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OuterClient {
    pub tty: String,
    pub session_id: String,
    pub session_name: String,
    pub focused: bool,
    pub application_pid: u32,
}

/// Platform-specific opaque reference to a GUI window, paired with its owning application PID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo<H> {
    pub handle: H,
    pub application_pid: u32,
    pub title: String,
    pub x: i32,
    pub y: i32,
}

/// One outer tmux client paired with its terminal window and screen coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Screen<H> {
    pub tty: String,
    pub session_id: String,
    pub application_pid: u32,
    pub handle: H,
    pub x: i32,
    pub y: i32,
}

/// Result of attempting to list windows for a set of outer clients.
pub enum WindowQuery<H> {
    /// Windows were queried (either via full window inspection or the unprivileged distinct-app
    /// fast path).
    Windows(Vec<WindowInfo<H>>),
    /// Multiple screens share one terminal application and the platform requires permission
    /// (macOS Accessibility) before windows within one application can be inspected or raised.
    PermissionRequired,
}

/// OS window-management boundary. macOS implements this via Accessibility (`AXUIElement`) +
/// `NSRunningApplication` (with an unprivileged `CGWindowListCopyWindowInfo` fast path across
/// distinct terminal apps); Linux/X11 can implement the same trait via `_NET_WM_NAME` and
/// `_NET_ACTIVE_WINDOW` without touching tmux or verb logic.
pub trait PlatformBackend {
    type Handle;

    /// Walks `client_pid`'s parent chain and returns the hosting GUI terminal application PID, or
    /// `None` if the client descends from `tmux_server_pid` or has no GUI application ancestor.
    fn resolve_application_pid(&self, client_pid: u32, tmux_server_pid: u32) -> Option<u32>;

    /// Lists visible standard windows for `application_pids`. When `distinct_applications` is true
    /// (at most one screen per application), implementations may use an unprivileged path.
    fn list_windows(
        &self,
        application_pids: &[u32],
        distinct_applications: bool,
    ) -> WindowQuery<Self::Handle>;

    /// Raises and focuses the window represented by `screen`.
    fn focus(&self, screen: &Screen<Self::Handle>) -> bool;

    /// Prompts the user for window-control permission when supported by the OS.
    fn prompt_permission(&self);
}

#[cfg(target_os = "macos")]
pub fn default_backend() -> macos::MacOsBackend {
    macos::MacOsBackend
}

#[cfg(not(target_os = "macos"))]
pub fn default_backend() -> other::UnsupportedBackend {
    other::UnsupportedBackend
}

/// Extracts the numeric suffix from a tty path (`/dev/ttys003` -> `"003"`, `/dev/pts/12` -> `"12"`).
pub fn tty_digits(tty: &str) -> &str {
    tty.trim_start_matches(|character: char| !character.is_ascii_digit())
}

/// Encodes a digit string into an invisible zero-width marker wrapped in [`SENTINEL`].
#[cfg(test)]
pub fn encode_title_marker(digits: &str) -> String {
    let mut encoded = String::from(SENTINEL);
    for digit in digits.chars() {
        if let Some((_, pair)) = DIGIT_CODES.iter().find(|(candidate, _)| *candidate == digit) {
            encoded.push(pair[0]);
            encoded.push(pair[1]);
        }
    }
    encoded.push_str(SENTINEL);
    encoded
}

/// Extracts and decodes the invisible zero-width tty-digit marker from a window title, if present.
pub fn decode_title_marker(title: &str) -> Option<String> {
    let start = title.find(SENTINEL)? + SENTINEL.len();
    let rest = &title[start..];
    let end = rest.find(SENTINEL)?;
    let payload = &rest[..end];
    if payload.is_empty() {
        return None;
    }
    let characters: Vec<char> = payload.chars().collect();
    if !characters.len().is_multiple_of(2) {
        return None;
    }
    let mut decoded = String::with_capacity(characters.len() / 2);
    for pair in characters.as_chunks::<2>().0 {
        let (digit, _) = DIGIT_CODES
            .iter()
            .find(|(_, code)| code[0] == pair[0] && code[1] == pair[1])?;
        decoded.push(*digit);
    }
    Some(decoded)
}

/// Strips the invisible zero-width characters used by the marker so visible titles compare cleanly.
pub fn strip_zero_width(text: &str) -> String {
    text.chars()
        .filter(|character| {
            !matches!(
                *character,
                ZERO_WIDTH_SPACE | ZERO_WIDTH_NON_JOINER | ZERO_WIDTH_JOINER | WORD_JOINER
            )
        })
        .collect()
}

/// Parses the output of the single batched tmux query (`S\t...`, `C\t...`, `P\t...`).
pub fn parse_tmux_snapshot(output: &str) -> TmuxSnapshot {
    let mut snapshot = TmuxSnapshot::default();
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("S\t") {
            let mut fields = rest.splitn(3, '\t');
            snapshot.server_pid = fields
                .next()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            snapshot.mark = fields.next().unwrap_or_default().to_owned();
            snapshot.current_tags = fields.next().unwrap_or_default().to_owned();
        } else if let Some(rest) = line.strip_prefix("C\t") {
            let mut fields = rest.splitn(5, '\t');
            let (Some(tty), Some(pid_text), Some(session_id), Some(session_name), flags) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next().unwrap_or_default(),
            ) else {
                continue;
            };
            let Ok(pid) = pid_text.parse::<u32>() else {
                continue;
            };
            let focused = flags.split(',').any(|flag| flag == "focused");
            snapshot.clients.push(TmuxClient {
                tty: tty.to_owned(),
                pid,
                session_id: session_id.to_owned(),
                session_name: session_name.to_owned(),
                focused,
            });
        } else if let Some(rest) = line.strip_prefix("P\t") {
            let mut fields = rest.splitn(3, '\t');
            let (Some(pane_tty), Some(pane_id), Some(session_id)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            snapshot.pane_ttys.insert(pane_tty.to_owned());
            snapshot
                .pane_sessions
                .insert(pane_id.to_owned(), session_id.to_owned());
        }
    }
    snapshot
}

/// Filters tmux clients down to outer GUI terminal clients by excluding pane ttys and resolving
/// each client's process ancestor chain through `backend`.
pub fn outer_clients<B: PlatformBackend>(
    snapshot: &TmuxSnapshot,
    backend: &B,
) -> Vec<OuterClient> {
    let mut outer = Vec::new();
    for client in &snapshot.clients {
        if snapshot.pane_ttys.contains(&client.tty) {
            continue;
        }
        let Some(application_pid) =
            backend.resolve_application_pid(client.pid, snapshot.server_pid)
        else {
            continue;
        };
        outer.push(OuterClient {
            tty: client.tty.clone(),
            session_id: client.session_id.clone(),
            session_name: client.session_name.clone(),
            focused: client.focused,
            application_pid,
        });
    }
    outer
}

/// Pairs outer tmux clients with their GUI windows using three tiers (invisible tty marker,
/// unambiguous visible session title, single-window fallback) and orders matched screens left to
/// right by `(x, y, tty)`.
pub fn match_and_order_screens<H>(
    clients: &[OuterClient],
    windows: Vec<WindowInfo<H>>,
    mark: &str,
) -> Vec<Screen<H>> {
    let mut windows: Vec<Option<WindowInfo<H>>> = windows.into_iter().map(Some).collect();
    let mut matched_indices: Vec<Option<usize>> = vec![None; clients.len()];

    let mut used_windows: HashSet<usize> = HashSet::new();

    // Tier 1: exact invisible zero-width tty-digit marker.
    for (client_index, client) in clients.iter().enumerate() {
        let expected_digits = tty_digits(&client.tty);
        if expected_digits.is_empty() {
            continue;
        }
        if let Some(window_index) = windows.iter().enumerate().find_map(|(index, slot)| {
            if used_windows.contains(&index) {
                return None;
            }
            let window = slot.as_ref()?;
            (window.application_pid == client.application_pid
                && decode_title_marker(&window.title).as_deref() == Some(expected_digits))
            .then_some(index)
        }) {
            matched_indices[client_index] = Some(window_index);
            used_windows.insert(window_index);
        }
    }

    // Tier 2: unambiguous visible title (`<mark> · <session_name>`).
    if !mark.is_empty() {
        for (client_index, client) in clients.iter().enumerate() {
            if matched_indices[client_index].is_some() {
                continue;
            }
            let duplicate_session_in_app = clients.iter().enumerate().any(|(other_index, other)| {
                other_index != client_index
                    && matched_indices[other_index].is_none()
                    && other.application_pid == client.application_pid
                    && other.session_name == client.session_name
            });
            if duplicate_session_in_app {
                continue;
            }
            let expected_title = format!("{mark} · {}", client.session_name);
            let candidates: Vec<usize> = windows
                .iter()
                .enumerate()
                .filter_map(|(index, slot)| {
                    if used_windows.contains(&index) {
                        return None;
                    }
                    let window = slot.as_ref()?;
                    if window.application_pid != client.application_pid {
                        return None;
                    }
                    let visible = strip_zero_width(&window.title);
                    (visible == expected_title || visible.contains(&expected_title))
                        .then_some(index)
                })
                .collect();
            if candidates.len() == 1 {
                matched_indices[client_index] = Some(candidates[0]);
                used_windows.insert(candidates[0]);
            }
        }
    }

    // Tier 3: single remaining unmatched client + single remaining unused window for an app PID.
    for (client_index, client) in clients.iter().enumerate() {
        if matched_indices[client_index].is_some() {
            continue;
        }
        let unmatched_in_app = clients
            .iter()
            .enumerate()
            .filter(|(index, other)| {
                matched_indices[*index].is_none()
                    && other.application_pid == client.application_pid
            })
            .count();
        if unmatched_in_app != 1 {
            continue;
        }
        let unused_in_app: Vec<usize> = windows
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                if used_windows.contains(&index) {
                    return None;
                }
                let window = slot.as_ref()?;
                (window.application_pid == client.application_pid).then_some(index)
            })
            .collect();
        if unused_in_app.len() == 1 {
            matched_indices[client_index] = Some(unused_in_app[0]);
            used_windows.insert(unused_in_app[0]);
        }
    }

    let mut screens: Vec<Screen<H>> = Vec::new();
    for (client_index, client) in clients.iter().enumerate() {
        let Some(window_index) = matched_indices[client_index] else {
            continue;
        };
        let Some(window) = windows[window_index].take() else {
            continue;
        };
        screens.push(Screen {
            tty: client.tty.clone(),
            session_id: client.session_id.clone(),
            application_pid: client.application_pid,
            handle: window.handle,
            x: window.x,
            y: window.y,
        });
    }

    screens.sort_by(|left, right| {
        (left.x, left.y, &left.tty).cmp(&(right.x, right.y, &right.tty))
    });
    screens
}

/// Resolves which outer client originated a `hop` from `session_id`: prefers an explicit
/// `client_tty` match, then a focused client on `session_id`, then the first client on
/// `session_id`.
pub fn resolve_origin_client<'a>(
    clients: &'a [OuterClient],
    session_id: &str,
    client_tty: Option<&str>,
) -> Option<&'a OuterClient> {
    if let Some(tty) = client_tty
        && let Some(client) = clients.iter().find(|client| client.tty == tty)
    {
        return Some(client);
    }
    clients
        .iter()
        .find(|client| client.session_id == session_id && client.focused)
        .or_else(|| clients.iter().find(|client| client.session_id == session_id))
}

/// Formats `@tx-screens` (`"<tty>=<n>/<total> "` per screen; empty with fewer than two screens).
pub fn format_screen_tags<H>(screens: &[Screen<H>]) -> String {
    if screens.len() < 2 {
        return String::new();
    }
    let total = screens.len();
    let mut output = String::new();
    for (index, screen) in screens.iter().enumerate() {
        output.push_str(&format!("{}={}/{} ", screen.tty, index + 1, total));
    }
    output
}

/// Finds the neighbor screen to the left or right of `own_tty` in left-to-right ordered `screens`.
pub fn neighbor_screen<'a, H>(
    screens: &'a [Screen<H>],
    own_tty: &str,
    direction: Direction,
) -> Option<&'a Screen<H>> {
    let position = screens.iter().position(|screen| screen.tty == own_tty)?;
    match direction {
        Direction::Left => position.checked_sub(1).and_then(|index| screens.get(index)),
        Direction::Right => screens.get(position + 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_round_trips_and_survives_surrounding_text() {
        let marker = encode_title_marker("049");
        let title = format!("1. tx · home{marker} — tmux");
        assert_eq!(decode_title_marker(&title).as_deref(), Some("049"));
        assert_eq!(strip_zero_width(&title), "1. tx · home — tmux");
    }

    #[test]
    fn marker_handles_all_digits_without_sentinel_collision() {
        for digits in ["0", "9", "99", "909", "0123456789", "9876543210"] {
            let marker = encode_title_marker(digits);
            assert_eq!(decode_title_marker(&marker).as_deref(), Some(digits));
        }
        assert_eq!(decode_title_marker("tx · home"), None);
        assert_eq!(decode_title_marker(&format!("tx{SENTINEL}{SENTINEL}")), None);
    }

    #[test]
    fn tty_digits_extracts_macos_and_linux_indices() {
        assert_eq!(tty_digits("/dev/ttys003"), "003");
        assert_eq!(tty_digits("/dev/pts/12"), "12");
        assert_eq!(tty_digits("/dev/console"), "");
    }

    #[test]
    fn parses_batched_tmux_snapshot() {
        let raw = "\
S\t10393\ttx\t/dev/ttys003=1/2 /dev/ttys001=2/2 
C\t/dev/ttys003\t72409\t$1\thome\tattached,focused,UTF-8
C\t/dev/ttys008\t7805\t$2\tdeveloper\tattached,UTF-8
P\t/dev/ttys008\t%1\t$1
P\t/dev/ttys012\t%2\t$2
";
        let snapshot = parse_tmux_snapshot(raw);
        assert_eq!(snapshot.server_pid, 10393);
        assert_eq!(snapshot.mark, "tx");
        assert_eq!(snapshot.current_tags, "/dev/ttys003=1/2 /dev/ttys001=2/2 ");
        assert_eq!(snapshot.clients.len(), 2);
        assert!(snapshot.clients[0].focused);
        assert!(!snapshot.clients[1].focused);
        assert!(snapshot.pane_ttys.contains("/dev/ttys008"));
        assert_eq!(snapshot.pane_sessions.get("%1").map(String::as_str), Some("$1"));
    }

    #[test]
    fn matches_same_session_windows_via_invisible_marker_and_orders_left_to_right() {
        let clients = vec![
            OuterClient {
                tty: "/dev/ttys001".to_owned(),
                session_id: "$1".to_owned(),
                session_name: "home".to_owned(),
                focused: true,
                application_pid: 1562,
            },
            OuterClient {
                tty: "/dev/ttys003".to_owned(),
                session_id: "$1".to_owned(),
                session_name: "home".to_owned(),
                focused: false,
                application_pid: 1562,
            },
        ];
        let windows = vec![
            WindowInfo {
                handle: "right",
                application_pid: 1562,
                title: format!("tx · home{}", encode_title_marker("001")),
                x: 0,
                y: 0,
            },
            WindowInfo {
                handle: "left",
                application_pid: 1562,
                title: format!("tx · home{}", encode_title_marker("003")),
                x: -2560,
                y: 0,
            },
        ];
        let screens = match_and_order_screens(&clients, windows, "tx");
        assert_eq!(screens.len(), 2);
        assert_eq!(screens[0].tty, "/dev/ttys003");
        assert_eq!(screens[0].handle, "left");
        assert_eq!(screens[1].tty, "/dev/ttys001");
        assert_eq!(screens[1].handle, "right");
        assert_eq!(
            format_screen_tags(&screens),
            "/dev/ttys003=1/2 /dev/ttys001=2/2 "
        );
        assert_eq!(
            neighbor_screen(&screens, "/dev/ttys003", Direction::Right).map(|s| s.handle),
            Some("right")
        );
        assert_eq!(
            neighbor_screen(&screens, "/dev/ttys003", Direction::Left),
            None
        );
        assert_eq!(
            neighbor_screen(&screens, "/dev/ttys001", Direction::Left).map(|s| s.handle),
            Some("left")
        );
    }

    #[test]
    fn falls_back_to_visible_title_and_single_window_per_app() {
        let clients = vec![
            OuterClient {
                tty: "/dev/ttys001".to_owned(),
                session_id: "$1".to_owned(),
                session_name: "left-view".to_owned(),
                focused: false,
                application_pid: 100,
            },
            OuterClient {
                tty: "/dev/ttys002".to_owned(),
                session_id: "$2".to_owned(),
                session_name: "right-view".to_owned(),
                focused: true,
                application_pid: 100,
            },
            OuterClient {
                tty: "/dev/ttys003".to_owned(),
                session_id: "$3".to_owned(),
                session_name: "third".to_owned(),
                focused: false,
                application_pid: 200,
            },
        ];
        let windows = vec![
            WindowInfo {
                handle: "iterm-right",
                application_pid: 100,
                title: "tx · right-view".to_owned(),
                x: 0,
                y: 0,
            },
            WindowInfo {
                handle: "iterm-left",
                application_pid: 100,
                title: "tx · left-view".to_owned(),
                x: -2560,
                y: 0,
            },
            WindowInfo {
                handle: "ghostty-far-right",
                application_pid: 200,
                title: "zsh".to_owned(),
                x: 1920,
                y: 0,
            },
        ];
        let screens = match_and_order_screens(&clients, windows, "tx");
        let handles: Vec<&str> = screens.iter().map(|screen| screen.handle).collect();
        assert_eq!(handles, vec!["iterm-left", "iterm-right", "ghostty-far-right"]);
        assert_eq!(
            format_screen_tags(&screens),
            "/dev/ttys001=1/3 /dev/ttys002=2/3 /dev/ttys003=3/3 "
        );
    }

    #[test]
    fn single_screen_produces_empty_tags() {
        let clients = vec![OuterClient {
            tty: "/dev/ttys001".to_owned(),
            session_id: "$1".to_owned(),
            session_name: "home".to_owned(),
            focused: true,
            application_pid: 100,
        }];
        let windows = vec![WindowInfo {
            handle: "only",
            application_pid: 100,
            title: "tx · home".to_owned(),
            x: 0,
            y: 0,
        }];
        let screens = match_and_order_screens(&clients, windows, "tx");
        assert_eq!(screens.len(), 1);
        assert_eq!(format_screen_tags(&screens), "");
    }

    #[test]
    fn resolves_origin_client_by_tty_then_focused_then_session() {
        let clients = vec![
            OuterClient {
                tty: "/dev/ttys001".to_owned(),
                session_id: "$1".to_owned(),
                session_name: "home".to_owned(),
                focused: false,
                application_pid: 100,
            },
            OuterClient {
                tty: "/dev/ttys002".to_owned(),
                session_id: "$1".to_owned(),
                session_name: "home".to_owned(),
                focused: true,
                application_pid: 100,
            },
        ];
        assert_eq!(
            resolve_origin_client(&clients, "$1", Some("/dev/ttys001")).map(|c| c.tty.as_str()),
            Some("/dev/ttys001")
        );
        assert_eq!(
            resolve_origin_client(&clients, "$1", None).map(|c| c.tty.as_str()),
            Some("/dev/ttys002")
        );
        assert_eq!(
            resolve_origin_client(&clients, "$1", Some("/dev/ttys999")).map(|c| c.tty.as_str()),
            Some("/dev/ttys002")
        );
    }
}
