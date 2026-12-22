//! The prefix+A picker, ported from main's `artifact_picker.rs`: a list in a popup over the pane,
//! drawn like the session picker's rows.
//!
//! Pure list logic ([`Picker`]), keys in and the chosen action out, around tx-client's editor
//! terminal layer. A row's key (`1`…`9`, then choose-tree's `M-a`…`M-z`, `M-A`…`M-Z`) moves the
//! cursor to that row, as j/k and the arrows move it by one. Then, as on a timeline lane, the
//! picks are tx-client's ways of showing a session ([`Show`]): Enter opens the cursor's row, f
//! focuses the pane showing it, a attaches it into a pane the operator picks next (attach-to), p
//! opens it in a popup. Esc, q or
//! Ctrl-C close. A list taller than the popup scrolls with the cursor.

use std::io;

use tx_client::editor::{Decoder, Key, Terminal, read_key, write_all};
use tx_client::render::{BOLD, RESET};
use tx_client::show::Show;
use tx_client::theme::{MARK, Role, active};

pub const HINT: &str = "key go to row   ⏎ open   f focus   a attach   p popup   Esc close";
/// Screen lines that are not list: the header, a blank line and the hint.
pub const CHROME_ROWS: usize = 3;

/// The key that picks row `index` (0-based), as choose-tree labels them: `1`…`9`, then `M-a`…
/// `M-z`, then `M-A`…`M-Z`; `None` past those.
pub fn row_key(index: usize) -> Option<Key> {
    match index {
        0..=8 => Some(Key::Char((b'1' + index as u8) as char)),
        9..=34 => Some(Key::Alt((b'a' + (index - 9) as u8) as char)),
        35..=60 => Some(Key::Alt((b'A' + (index - 35) as u8) as char)),
        _ => None,
    }
}

/// The row a key picks: the inverse of [`row_key`].
fn row_index(key: Key) -> Option<usize> {
    match key {
        Key::Char(digit @ '1'..='9') => Some(digit as usize - '1' as usize),
        Key::Alt(letter @ 'a'..='z') => Some(9 + letter as usize - 'a' as usize),
        Key::Alt(letter @ 'A'..='Z') => Some(35 + letter as usize - 'A' as usize),
        _ => None,
    }
}

/// `row_key`'s label for the row's left edge: `(1)`, `(M-a)`.
pub fn row_label(index: usize) -> String {
    match row_key(index) {
        Some(Key::Char(digit)) => format!("({digit})"),
        Some(Key::Alt(letter)) => format!("(M-{letter})"),
        _ => String::new(),
    }
}

/// A pick: how to show which row.
pub type Pick = (Show, usize);

/// One line of the list: a section title (not selectable) or a fully styled row (SGR, no
/// background). Rows are numbered in order across sections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Section(String),
    Row(String),
}

impl Item {
    pub fn text(&self) -> &str {
        match self {
            Self::Section(text) | Self::Row(text) => text,
        }
    }
}

/// The list state: `items` in display order, `header` the dim column line above them, the
/// cursor counted over the rows only.
pub struct Picker<'a> {
    header: &'a str,
    items: &'a [Item],
    rows: usize,
    cursor: usize,
}

impl<'a> Picker<'a> {
    pub fn new(header: &'a str, items: &'a [Item]) -> Self {
        Self {
            header,
            items,
            rows: items
                .iter()
                .filter(|item| matches!(item, Item::Row(_)))
                .count(),
            cursor: 0,
        }
    }

    /// `Some(Some(pick))` chooses, `Some(None)` cancels, `None` keeps going.
    pub fn handle(&mut self, key: Key) -> Option<Option<Pick>> {
        match key {
            Key::Up | Key::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            Key::Down | Key::Char('j') => {
                self.cursor = (self.cursor + 1).min(self.rows.saturating_sub(1));
            }
            Key::Enter | Key::Char('\r') | Key::Char('\n') => {
                return Some(self.row().map(|index| (Show::Open, index)));
            }
            Key::Char('f') => return Some(self.row().map(|index| (Show::Focus, index))),
            Key::Char('a') => return Some(self.row().map(|index| (Show::AttachTo, index))),
            Key::Char('p') => return Some(self.row().map(|index| (Show::Popup, index))),
            Key::Char('1'..='9') | Key::Alt(_) => {
                if let Some(index) = row_index(key).filter(|index| *index < self.rows) {
                    self.cursor = index;
                }
            }
            Key::Char('\x1b' | 'q' | '\x03') => return Some(None),
            _ => {}
        }
        None
    }

    fn row(&self) -> Option<usize> {
        (self.rows > 0).then_some(self.cursor)
    }

    /// The position in `items` of the cursor's row.
    fn cursor_item(&self) -> usize {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, item)| matches!(item, Item::Row(_)))
            .nth(self.cursor)
            .map_or(0, |(position, _)| position)
    }

    /// The screen: the header, the items that fit between it and the hint (scrolled just far
    /// enough to show the cursor's row, on the selection background), the hint last.
    pub fn render(&self, height: usize, width: usize) -> String {
        let theme = active();
        let muted = theme.ansi_fg(Role::Muted);
        let accent = theme.ansi_fg(Role::Accent);
        let selection_bg = theme.ansi_bg(Role::Selection);
        let selection = if selection_bg.is_empty() {
            "\x1b[7m"
        } else {
            &selection_bg
        };
        let mut out = String::from("\x1b[0m\x1b[H\x1b[2J");
        let mut put = |screen_row: usize, text: &str| {
            if screen_row < height {
                out += &format!("\x1b[{};1H{text}{RESET}", screen_row + 1);
            }
        };
        put(0, &format!("{muted}{}", self.header));
        let visible = height.saturating_sub(CHROME_ROWS).max(1);
        let first = (self.cursor_item() + 1).saturating_sub(visible);
        let mut row = self.items[..first]
            .iter()
            .filter(|item| matches!(item, Item::Row(_)))
            .count();
        for (offset, item) in self.items[first..].iter().take(visible).enumerate() {
            let line = match item {
                Item::Section(title) => format!("{accent}{BOLD}{title}"),
                Item::Row(line) if row == self.cursor => {
                    let fill = width.saturating_sub(visible_width(line));
                    format!("{selection}{line}{}", " ".repeat(fill))
                }
                Item::Row(line) => line.clone(),
            };
            if matches!(item, Item::Row(_)) {
                row += 1;
            }
            put(1 + offset, &line);
        }
        if height >= CHROME_ROWS {
            put(height - 1, &format!("{muted}{HINT}"));
        }
        out
    }

    /// A centered bordered modal painted directly over the existing screen (without clearing it),
    /// matching the tmux popup look so Esc/q can return straight to the caller beneath.
    pub fn render_overlay(&self, title: &str, screen_height: usize, screen_width: usize) -> String {
        let content_max = self
            .items
            .iter()
            .map(|item| visible_width(item.text()))
            .chain([visible_width(self.header), HINT.chars().count()])
            .max()
            .unwrap_or(0);
        let box_width = (content_max + 4).min(screen_width).max(4);
        let box_height = (self.items.len().max(1) + CHROME_ROWS + 2)
            .min(screen_height)
            .max(3);
        let top = screen_height.saturating_sub(box_height) / 2;
        let left = screen_width.saturating_sub(box_width) / 2;
        let inner_width = box_width.saturating_sub(2);
        let content_width = inner_width.saturating_sub(2);
        let inner_height = box_height.saturating_sub(2);

        let theme = active();
        let border = theme.ansi_fg(Role::RuleActive);
        let muted = theme.ansi_fg(Role::Muted);
        let accent = theme.ansi_fg(Role::Accent);
        let text_fg = theme.ansi_fg(Role::Text);
        let surface_bg = if theme.has_fills() {
            theme.ansi_bg(Role::Surface)
        } else {
            String::new()
        };
        let selection_bg = theme.ansi_bg(Role::Selection);
        let selection = if selection_bg.is_empty() {
            "\x1b[7m"
        } else {
            &selection_bg
        };

        let mut out = String::new();
        let position = |row: usize| format!("\x1b[{};{}H", top + row + 1, left + 1);

        // Top border with `tx · <title>` matching `tx_client::theme::popup_title`.
        let title_trimmed = title.trim();
        let fixed_chrome = 2 + MARK.chars().count() + 4; // `─ ` + MARK + ` · ` + ` `
        let label_room = inner_width.saturating_sub(fixed_chrome);
        let mut shown_title: String = title_trimmed.chars().take(label_room).collect();
        let header_used = if label_room > 0 {
            let used = fixed_chrome + shown_title.chars().count();
            if used <= inner_width {
                used
            } else {
                shown_title.clear();
                0
            }
        } else {
            shown_title.clear();
            0
        };
        let top_line = if !shown_title.is_empty() {
            let dashes = "─".repeat(inner_width.saturating_sub(header_used));
            format!(
                "{RESET}{surface_bg}{border}╭─ {accent}{BOLD}{MARK}{RESET}{surface_bg}{border} · {text_fg}{shown_title}{border} {dashes}╮{RESET}"
            )
        } else {
            let dashes = "─".repeat(inner_width);
            format!("{RESET}{surface_bg}{border}╭{dashes}╮{RESET}")
        };
        out += &position(0);
        out += &top_line;

        let mut inner_rows: Vec<String> = vec![String::new(); inner_height];
        if inner_height > 0 {
            let (clipped, width) = clip_ansi(self.header, content_width);
            let fill = " ".repeat(content_width.saturating_sub(width));
            inner_rows[0] = format!("{muted}{clipped}{fill}");
        }
        let visible = inner_height.saturating_sub(CHROME_ROWS).max(1);
        let first = (self.cursor_item() + 1).saturating_sub(visible);
        let mut row = self.items[..first]
            .iter()
            .filter(|item| matches!(item, Item::Row(_)))
            .count();
        for (offset, item) in self.items[first..].iter().take(visible).enumerate() {
            let target = 1 + offset;
            if target >= inner_height {
                break;
            }
            let body = match item {
                Item::Section(section_title) => {
                    let (clipped, width) = clip_ansi(section_title, content_width);
                    let fill = " ".repeat(content_width.saturating_sub(width));
                    format!("{accent}{BOLD}{clipped}{fill}")
                }
                Item::Row(line) if row == self.cursor => {
                    let (clipped, width) = clip_ansi(line, content_width);
                    let fill = " ".repeat(content_width.saturating_sub(width));
                    format!("{selection}{clipped}{fill}")
                }
                Item::Row(line) => {
                    let (clipped, width) = clip_ansi(line, content_width);
                    let fill = " ".repeat(content_width.saturating_sub(width));
                    format!("{clipped}{fill}")
                }
            };
            if matches!(item, Item::Row(_)) {
                row += 1;
            }
            inner_rows[target] = body;
        }
        if inner_height >= CHROME_ROWS {
            let (clipped, width) = clip_ansi(HINT, content_width);
            let fill = " ".repeat(content_width.saturating_sub(width));
            inner_rows[inner_height - 1] = format!("{muted}{clipped}{fill}");
        }

        let blank_body = " ".repeat(content_width);
        for (offset, body) in inner_rows.into_iter().enumerate() {
            let body = if body.is_empty() {
                blank_body.as_str()
            } else {
                body.as_str()
            };
            out += &position(1 + offset);
            out += &format!(
                "{RESET}{surface_bg}{border}│ {RESET}{surface_bg}{body}{RESET}{surface_bg} {border}│{RESET}"
            );
        }

        let bottom_dashes = "─".repeat(inner_width);
        out += &position(box_height - 1);
        out += &format!("{RESET}{surface_bg}{border}╰{bottom_dashes}╯{RESET}");
        out
    }
}

/// Clips `text` to at most `max_width` visible characters, preserving SGR sequences verbatim.
fn clip_ansi(text: &str, max_width: usize) -> (String, usize) {
    let mut out = String::new();
    let mut width = 0;
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\x1b' && characters.peek() == Some(&'[') {
            out.push(character);
            for inner in characters.by_ref() {
                out.push(inner);
                if inner == 'm' {
                    break;
                }
            }
        } else if width < max_width {
            out.push(character);
            width += 1;
        }
    }
    (out, width)
}

/// Columns a styled line occupies: SGR sequences (`ESC [ … m`) take none.
pub fn visible_width(text: &str) -> usize {
    let mut width = 0;
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\x1b' && characters.peek() == Some(&'[') {
            for inner in characters.by_ref() {
                if inner == 'm' {
                    break;
                }
            }
        } else {
            width += 1;
        }
    }
    width
}

/// Run the picker on the controlling terminal; `None` on Esc / q / Ctrl-C.
pub fn pick(header: &str, items: &[Item]) -> io::Result<Option<Pick>> {
    let _terminal = Terminal::open()?;
    let mut picker = Picker::new(header, items);
    let mut decoder = Decoder::default();
    loop {
        let (height, width) = Terminal::size();
        write_all(picker.render(height, width).as_bytes())?;
        let key = read_key(&mut decoder, (height, width))?;
        if let Some(chosen) = picker.handle(key) {
            return Ok(chosen);
        }
    }
}

/// Run the picker as a centered bordered overlay on top of the caller's existing screen.
pub fn pick_overlay(title: &str, header: &str, items: &[Item]) -> io::Result<Option<Pick>> {
    let _terminal = Terminal::open_overlay()?;
    let mut picker = Picker::new(header, items);
    let mut decoder = Decoder::default();
    loop {
        let (height, width) = Terminal::size();
        write_all(picker.render_overlay(title, height, width).as_bytes())?;
        let key = read_key(&mut decoder, (height, width))?;
        if let Some(chosen) = picker.handle(key) {
            return Ok(chosen);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_go_to_a_row_enter_opens_f_focuses_a_attaches_to_p_pops_up() {
        let items = vec![
            Item::Section("X".to_owned()),
            Item::Row("a".to_owned()),
            Item::Section("Y".to_owned()),
            Item::Row("b".to_owned()),
            Item::Row("c".to_owned()),
        ];
        let mut picker = Picker::new("H", &items);
        assert_eq!(picker.handle(Key::Down), None);
        assert_eq!(picker.handle(Key::Enter), Some(Some((Show::Open, 1))));
        assert_eq!(picker.handle(Key::Char('f')), Some(Some((Show::Focus, 1))));
        assert_eq!(picker.handle(Key::Char('3')), None);
        assert_eq!(
            picker.handle(Key::Char('a')),
            Some(Some((Show::AttachTo, 2)))
        );
        assert_eq!(picker.handle(Key::Char('1')), None);
        assert_eq!(picker.handle(Key::Char('p')), Some(Some((Show::Popup, 0))));
        assert_eq!(picker.handle(Key::Char('0')), None);
        assert_eq!(picker.handle(Key::Char('7')), None);
        assert_eq!(picker.handle(Key::Char('l')), None);
        assert_eq!(picker.handle(Key::Char('q')), Some(None));
    }

    #[test]
    fn rows_past_nine_take_meta_letters() {
        assert_eq!(row_key(0), Some(Key::Char('1')));
        assert_eq!(row_key(8), Some(Key::Char('9')));
        assert_eq!(row_key(9), Some(Key::Alt('a')));
        assert_eq!(row_key(34), Some(Key::Alt('z')));
        assert_eq!(row_key(35), Some(Key::Alt('A')));
        assert_eq!(row_key(60), Some(Key::Alt('Z')));
        assert_eq!(row_key(61), None);
        for index in 0..61 {
            assert_eq!(row_index(row_key(index).unwrap()), Some(index));
        }
        assert_eq!(row_label(9), "(M-a)");
        let items: Vec<Item> = (0..12).map(|i| Item::Row(i.to_string())).collect();
        let mut picker = Picker::new("H", &items);
        assert_eq!(picker.handle(Key::Alt('c')), None);
        assert_eq!(picker.handle(Key::Alt('d')), None);
        assert_eq!(picker.handle(Key::Char('p')), Some(Some((Show::Popup, 11))));
    }

    #[test]
    fn a_list_taller_than_the_screen_scrolls_with_the_cursor() {
        let mut items = vec![Item::Section("S".to_owned())];
        items.extend((0..10).map(|i| Item::Row(format!("row{i}"))));
        let mut picker = Picker::new("H", &items);
        // 7 lines: header, 4 of list, a blank, the hint.
        let screen = picker.render(7, 20);
        assert!(screen.contains("S") && screen.contains("row2") && !screen.contains("row3"));
        assert!(screen.contains(HINT));
        for _ in 0..5 {
            picker.handle(Key::Down);
        }
        let screen = picker.render(7, 20);
        assert!(screen.contains("row2") && screen.contains("row5"));
        assert!(!screen.contains("row1") && !screen.contains("row6"));
        assert!(screen.contains(HINT));
    }

    #[test]
    fn empty_list_chooses_nothing() {
        let items = vec![Item::Section("X".to_owned())];
        let mut picker = Picker::new("H", &items);
        assert_eq!(picker.handle(Key::Enter), Some(None));
    }

    #[test]
    fn visible_width_skips_sgr() {
        assert_eq!(visible_width("\x1b[38;5;1m[x]\x1b[39m y"), 5);
    }

    #[test]
    fn overlay_renders_centered_box_with_title_and_hint() {
        let items = vec![
            Item::Section("ARTIFACTS".to_owned()),
            Item::Row("plan".to_owned()),
        ];
        let picker = Picker::new("NAME", &items);
        let screen = picker.render_overlay("alpha", 30, 118);
        assert!(screen.contains("╭─"));
        assert!(screen.contains("alpha"));
        assert!(screen.contains("ARTIFACTS"));
        assert!(screen.contains("plan"));
        assert!(screen.contains(HINT));
        assert!(screen.contains("╰─"));
        assert!(
            !screen.contains("\x1b[2J"),
            "overlay must not clear the screen behind it"
        );
        // Every rendered row of the box has identical visible width.
        let rows: Vec<usize> = screen
            .split("\x1b[")
            .filter(|part| part.contains('H'))
            .map(|part| {
                let after = part.split_once('H').unwrap().1;
                visible_width(after)
            })
            .collect();
        assert!(rows.len() >= 6, "{rows:?}");
        assert!(
            rows.iter().all(|width| *width == rows[0]),
            "box rows must align: {rows:?}"
        );
    }
}
