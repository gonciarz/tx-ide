//! Shared bottom-drawer message box for sending an operator instruction to any running agent
//! (`tx ui message`, picker, timeline, graph).
//!
//! Ratatui surfaces (`timeline`, `graph`) embed [`MessageBox::render_drawer`] directly over the
//! bottom of their frame via [`MessageBox::split`]. Standalone callers (`tx ui message`, `picker`)
//! call [`compose`], which validates the target, paints the same bottom drawer over the current
//! terminal without clearing existing content, and delivers as `<from-user>`.

use std::io::{self, Write};
use std::ops::Range;

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, read as read_event};
use crossterm::queue;
use crossterm::style::{
    Attribute, Color as CrosstermColor, Print, ResetColor, SetAttribute, SetBackgroundColor,
    SetForegroundColor,
};
use crossterm::terminal::{
    DisableLineWrap, EnableLineWrap, disable_raw_mode, enable_raw_mode, size as terminal_size,
};
use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect;
use ratatui_core::style::{Color, Modifier, Style};
use tx_core::{AgentId, CoreError, DeliveryReceipt, LlmEngineState, SendOptions, Sender, TxCore};

use crate::editor::char_width;
use crate::theme::{Role, active};
use crate::tmux::Ui;

/// Minimum rows the bottom drawer takes inside a surface (1 input row + 2 rules + footer).
pub const DRAWER_HEIGHT: u16 = 4;
const MAX_INPUT_ROWS: u16 = 8;
const FOOTER_HINT: &str = "enter send · esc cancel";

/// Outcome of handling one key event in [`MessageBox`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageAction {
    Stay,
    Cancel,
    Submit(String),
}

/// Pure state and themed `ratatui-core` renderer for the shared message drawer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageBox {
    target_name: String,
    characters: Vec<char>,
    cursor: usize,
    scroll_row: usize,
    last_content_width: usize,
}

impl MessageBox {
    pub fn new(target_name: impl Into<String>) -> Self {
        Self {
            target_name: target_name.into(),
            characters: Vec::new(),
            cursor: 0,
            scroll_row: 0,
            last_content_width: 0,
        }
    }

    pub fn target_name(&self) -> &str {
        &self.target_name
    }

    pub fn text(&self) -> String {
        self.characters.iter().collect()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Handle one key press: typing, navigation, editing, Enter to submit, Esc / Ctrl-C to cancel.
    pub fn handle_key(&mut self, key: KeyEvent) -> MessageAction {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match (key.code, control) {
            (KeyCode::Esc, _) | (KeyCode::Char('c'), true) => return MessageAction::Cancel,
            (KeyCode::Enter, _) => {
                let text = self.text();
                return if text.trim().is_empty() {
                    MessageAction::Cancel
                } else {
                    MessageAction::Submit(text)
                };
            }
            _ => {}
        }

        let normalized = match (key.code, control) {
            (KeyCode::Char('b'), true) => KeyCode::Left,
            (KeyCode::Char('f'), true) => KeyCode::Right,
            (KeyCode::Char('a'), true) => KeyCode::Home,
            (KeyCode::Char('e'), true) => KeyCode::End,
            (KeyCode::Char('h'), true) => KeyCode::Backspace,
            (KeyCode::Char('d'), true) => KeyCode::Delete,
            (code, _) => code,
        };

        match (normalized, control) {
            (KeyCode::Char('u'), true) => {
                self.characters.drain(..self.cursor);
                self.cursor = 0;
            }
            (KeyCode::Char('k'), true) => {
                self.characters.truncate(self.cursor);
            }
            (KeyCode::Char('w'), true) => {
                let mut start = self.cursor;
                while start > 0 && self.characters[start - 1].is_whitespace() {
                    start -= 1;
                }
                while start > 0 && !self.characters[start - 1].is_whitespace() {
                    start -= 1;
                }
                self.characters.drain(start..self.cursor);
                self.cursor = start;
            }
            (KeyCode::Backspace, _) if self.cursor > 0 => {
                self.cursor -= 1;
                self.characters.remove(self.cursor);
            }
            (KeyCode::Delete, _) if self.cursor < self.characters.len() => {
                self.characters.remove(self.cursor);
            }
            (KeyCode::Left, _) => self.cursor = self.cursor.saturating_sub(1),
            (KeyCode::Right, _) => self.cursor = (self.cursor + 1).min(self.characters.len()),
            (KeyCode::Up, _) => self.move_vertical(-1),
            (KeyCode::Down, _) => self.move_vertical(1),
            (KeyCode::Home, _) => self.cursor = 0,
            (KeyCode::End, _) => self.cursor = self.characters.len(),
            (KeyCode::Char(character), false)
                if !key.modifiers.contains(KeyModifiers::ALT) && !character.is_control() =>
            {
                self.characters.insert(self.cursor, character);
                self.cursor += 1;
            }
            _ => {}
        }
        MessageAction::Stay
    }

    fn prefix(&self) -> String {
        format!("message {} {} ", self.target_name, active().glyphs.prompt)
    }

    fn prefix_width(prefix: &str, content_width: usize) -> usize {
        let max_prefix = content_width.saturating_sub(4).max(1);
        prefix
            .chars()
            .map(char_width)
            .sum::<usize>()
            .min(max_prefix)
    }

    /// Word-wrap the message text into visual line ranges (line 0 begins after the prompt prefix).
    /// Returns `(lines, prefix_shown_cols, cursor_row, cursor_column)`.
    fn wrap(&self, content_width: usize) -> (Vec<Range<usize>>, usize, usize, usize) {
        let width = content_width.max(1);
        let prefix = self.prefix();
        let prefix_cols = Self::prefix_width(&prefix, width);
        let total = self.characters.len();
        let mut lines = Vec::new();
        let mut start = 0;

        while start < total {
            let line_capacity = if lines.is_empty() {
                width.saturating_sub(prefix_cols).max(1)
            } else {
                width
            };
            let mut end = start;
            let mut used = 0;
            let mut last_space = None;
            while end < total {
                let cell_width = char_width(self.characters[end]).max(1);
                if used + cell_width > line_capacity {
                    break;
                }
                if self.characters[end] == ' ' {
                    last_space = Some(end);
                }
                used += cell_width;
                end += 1;
            }
            if end == total {
                lines.push(start..end);
                break;
            }
            if end == start {
                end = start + 1;
            } else if let Some(space) = last_space
                && space >= start
                && (space > start || !lines.is_empty())
            {
                end = space + 1;
            }
            lines.push(start..end);
            start = end;
        }
        if lines.is_empty() {
            lines.push(0..0);
        }

        // If the cursor sits at the end of a full line, add a blank row so the caret stays visible.
        let last_index = lines.len() - 1;
        let last_start_col = if last_index == 0 { prefix_cols } else { 0 };
        let last_used = self.slice_width(lines[last_index].clone());
        if self.cursor == total && last_start_col + last_used >= width {
            lines.push(total..total);
        }

        let (mut cursor_row, mut cursor_column) = (0, prefix_cols);
        for (row, range) in lines.iter().enumerate() {
            let start_col = if row == 0 { prefix_cols } else { 0 };
            let is_last = row + 1 == lines.len();
            if self.cursor < range.end || (self.cursor == range.end && is_last) {
                cursor_row = row;
                cursor_column = start_col + self.slice_width(range.start..self.cursor);
                break;
            }
        }
        (lines, prefix_cols, cursor_row, cursor_column)
    }

    fn slice_width(&self, range: Range<usize>) -> usize {
        self.characters[range]
            .iter()
            .map(|&character| char_width(character).max(1))
            .sum()
    }

    fn move_vertical(&mut self, delta: isize) {
        if self.last_content_width == 0 {
            return;
        }
        let (lines, prefix_cols, cursor_row, cursor_column) = self.wrap(self.last_content_width);
        let target_row = cursor_row as isize + delta;
        if target_row < 0 || target_row >= lines.len() as isize {
            return;
        }
        let target_row = target_row as usize;
        let range = &lines[target_row];
        let mut column = if target_row == 0 { prefix_cols } else { 0 };
        let mut index = range.start;
        while index < range.end {
            let cell_width = char_width(self.characters[index]).max(1);
            if column + cell_width > cursor_column {
                break;
            }
            column += cell_width;
            index += 1;
        }
        self.cursor = index;
    }

    /// Total rows needed for [`Self::render_drawer`] at `width`, growing up to `MAX_INPUT_ROWS`
    /// input lines as text wraps.
    pub fn drawer_height(&self, width: u16) -> u16 {
        let content_width = usize::from(width.saturating_sub(2)).max(1);
        let (lines, _, _, _) = self.wrap(content_width);
        let input_rows = (lines.len() as u16).clamp(1, MAX_INPUT_ROWS);
        input_rows + 3
    }

    /// Split `screen` into `(body, drawer)` rectangles with the drawer capped at half the height.
    pub fn split(&self, screen: Rect) -> (Rect, Rect) {
        let height = self.drawer_height(screen.width).min(screen.height / 2);
        let body = Rect::new(
            screen.x,
            screen.y,
            screen.width,
            screen.height.saturating_sub(height),
        );
        let drawer = Rect::new(screen.x, body.y + body.height, screen.width, height);
        (body, drawer)
    }

    /// Draw as a bottom drawer inside `area` (top rule, wrapped input lines, bottom rule, footer).
    pub fn render_drawer(&mut self, buffer: &mut Buffer, area: Rect) {
        if area.height < DRAWER_HEIGHT || area.width < 4 {
            return;
        }
        let theme = active();
        fill_surface(buffer, area, surface_style());
        draw_rule(buffer, area.x, area.y, area.width, theme.style(Role::Rule));

        let input_rows = area.height - 3;
        let content_width = usize::from(area.width.saturating_sub(2)).max(1);
        self.last_content_width = content_width;
        let (lines, prefix_cols, cursor_row, cursor_column) = self.wrap(content_width);
        let visible_rows = usize::from(input_rows).max(1);
        if cursor_row < self.scroll_row {
            self.scroll_row = cursor_row;
        } else if cursor_row >= self.scroll_row + visible_rows {
            self.scroll_row = cursor_row + 1 - visible_rows;
        }
        self.scroll_row = self
            .scroll_row
            .min(lines.len().saturating_sub(visible_rows));

        let prefix = self.prefix();
        let text_style = theme.style(Role::Text);
        let accent_bold = theme.bold(Role::Accent);
        for (offset, line_index) in (self.scroll_row..lines.len())
            .take(visible_rows)
            .enumerate()
        {
            let row_y = area.y + 1 + offset as u16;
            let start_col = if line_index == 0 {
                buffer.set_stringn(area.x + 1, row_y, &prefix, prefix_cols, accent_bold);
                prefix_cols
            } else {
                0
            };
            let slice: String = self.characters[lines[line_index].clone()].iter().collect();
            let room = content_width.saturating_sub(start_col);
            buffer.set_stringn(
                area.x + 1 + start_col as u16,
                row_y,
                &slice,
                room,
                text_style,
            );
        }

        let cursor_y = area.y + 1 + (cursor_row - self.scroll_row) as u16;
        let cursor_x = area.x + 1 + cursor_column.min(content_width.saturating_sub(1)) as u16;
        if self.cursor < self.characters.len() {
            if let Some(cell) = buffer.cell_mut((cursor_x, cursor_y)) {
                cell.set_style(theme.style(Role::Accent).add_modifier(Modifier::REVERSED));
            }
        } else {
            buffer.set_string(cursor_x, cursor_y, "▏", theme.style(Role::Accent));
        }

        let divider_y = area.y + 1 + input_rows;
        draw_rule(
            buffer,
            area.x,
            divider_y,
            area.width,
            theme.style(Role::Rule),
        );
        buffer.set_stringn(
            area.x + 1,
            divider_y + 1,
            FOOTER_HINT,
            content_width,
            theme.style(Role::Muted),
        );
    }
}

/// Surface background paired with primary text foreground (never setting `Role::Surface` as fg).
fn surface_style() -> Style {
    let theme = active();
    let mut style = theme.style(Role::Text);
    if let Some(background) = theme.color(Role::Surface).filter(|_| theme.has_fills()) {
        style = style.bg(background);
    }
    style
}

fn fill_surface(buffer: &mut Buffer, area: Rect, style: Style) {
    for row in area.y..area.y + area.height {
        for column in area.x..area.x + area.width {
            if let Some(cell) = buffer.cell_mut((column, row)) {
                cell.reset();
                cell.set_style(style);
            }
        }
    }
}

fn draw_rule(buffer: &mut Buffer, x: u16, y: u16, width: u16, style: Style) {
    for column in x..x + width {
        buffer.set_string(column, y, "─", style);
    }
}

/// Confirmation message shown after a successful operator send.
pub fn sent_confirmation(name: &str) -> String {
    format!("→ {name}: sent")
}

/// Resolve the `via` view label for an operator-originated message (never `$TX_SESSION_ID`).
pub fn resolve_via(core: &TxCore) -> Option<String> {
    std::env::var("TMUX_PANE")
        .ok()
        .and_then(|pane| core.view_of_pane(&pane))
}

/// Deliver `text` to `target` as the operator (`<from-user>`), ignoring any `$TX_SESSION_ID`.
pub fn send_as_operator(
    core: &TxCore,
    target: &AgentId,
    text: &str,
    via: Option<String>,
) -> Result<DeliveryReceipt, CoreError> {
    core.send_message(target, text, SendOptions::from(Sender::User { via }))
}

struct RawOverlayGuard;

impl RawOverlayGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawOverlayGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = queue!(stdout, ResetColor, EnableLineWrap, Show);
        let _ = stdout.flush();
        let _ = disable_raw_mode();
    }
}

/// Paint [`MessageBox::render_drawer`] at the bottom of the current terminal without clearing
/// existing content or switching to the alternate screen.
pub fn run_drawer_overlay(target_name: &str) -> io::Result<Option<String>> {
    let _guard = RawOverlayGuard::enter()?;
    let mut message_box = MessageBox::new(target_name);
    let mut max_drawn_height: u16 = 0;
    let mut stdout = io::stdout();

    loop {
        let (columns, rows) = terminal_size().unwrap_or((80, 24));
        let height = message_box
            .drawer_height(columns)
            .max(max_drawn_height)
            .min(rows);
        max_drawn_height = height;
        let top_row = rows.saturating_sub(height);
        let area = Rect::new(0, 0, columns, height);
        let mut buffer = Buffer::empty(area);
        message_box.render_drawer(&mut buffer, area);
        paint_drawer_rows(&mut stdout, &buffer, top_row)?;

        match read_event()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => match message_box.handle_key(key)
            {
                MessageAction::Stay => {}
                MessageAction::Cancel => return Ok(None),
                MessageAction::Submit(text) => return Ok(Some(text)),
            },
            Event::Resize(_, _) => max_drawn_height = 0,
            _ => {}
        }
    }
}

/// Validate `target` (rejecting views, missing, and ended agents), open the bottom drawer overlay,
/// deliver as `<from-user>`, and show confirmation on tmux's status line when inside tmux.
/// Returns `Ok(Some(confirmation))` on send, `Ok(None)` on cancel, or `Err(reason)` on failure.
pub fn compose(core: &TxCore, target: &str) -> Result<Option<String>, String> {
    let ui = Ui::from_core(core);
    if crate::remote::split_target(target).is_some() {
        let Some(text) =
            run_drawer_overlay(target).map_err(|error| format!("terminal: {error}"))?
        else {
            return Ok(None);
        };
        crate::remote::send_message(core, target, &text)
            .map_err(|error| format!("message {target}: {error}"))?;
        let confirmation = sent_confirmation(target);
        if ui.inside()
            && let Ok(client) = ui.terminal_client()
        {
            ui.display_status(&client, &confirmation);
        }
        return Ok(Some(confirmation));
    }
    let id = match core.resolve(target) {
        Ok(id) => id,
        Err(CoreError::NotFound(_)) if ui.is_view(target) => {
            return Err(format!("\"{target}\" is a view, not an agent"));
        }
        Err(CoreError::NotFound(_)) => return Err(format!("agent \"{target}\" not found")),
        Err(error) => return Err(error.to_string()),
    };
    let agent = core.get_agent(&id).map_err(|error| error.to_string())?;
    if agent.state == LlmEngineState::Ended {
        return Err(format!("\"{}\" has ended", agent.name));
    }
    let Some(text) =
        run_drawer_overlay(&agent.name).map_err(|error| format!("terminal: {error}"))?
    else {
        return Ok(None);
    };
    send_as_operator(core, &id, &text, resolve_via(core))
        .map_err(|error| format!("message {}: {error}", agent.name))?;
    let confirmation = sent_confirmation(&agent.name);
    if ui.inside()
        && let Ok(client) = ui.terminal_client()
    {
        ui.display_status(&client, &confirmation);
    }
    Ok(Some(confirmation))
}

fn paint_drawer_rows(out: &mut impl Write, buffer: &Buffer, top_row: u16) -> io::Result<()> {
    queue!(out, Hide, DisableLineWrap, ResetColor)?;
    let mut last_style = Style::default();
    for row in 0..buffer.area.height {
        queue!(out, MoveTo(0, top_row + row))?;
        for column in 0..buffer.area.width {
            let cell = &buffer[(column, row)];
            let style = cell.style();
            if style != last_style {
                queue_style(out, style)?;
                last_style = style;
            }
            queue!(out, Print(cell.symbol()))?;
        }
    }
    queue!(out, ResetColor, EnableLineWrap)?;
    out.flush()
}

fn queue_style(out: &mut impl Write, style: Style) -> io::Result<()> {
    queue!(out, ResetColor)?;
    if style.add_modifier.contains(Modifier::BOLD) {
        queue!(out, SetAttribute(Attribute::Bold))?;
    }
    if style.add_modifier.contains(Modifier::DIM) {
        queue!(out, SetAttribute(Attribute::Dim))?;
    }
    if style.add_modifier.contains(Modifier::ITALIC) {
        queue!(out, SetAttribute(Attribute::Italic))?;
    }
    if style.add_modifier.contains(Modifier::REVERSED) {
        queue!(out, SetAttribute(Attribute::Reverse))?;
    }
    if let Some(color) = style.fg.and_then(to_crossterm_color) {
        queue!(out, SetForegroundColor(color))?;
    }
    if let Some(color) = style.bg.and_then(to_crossterm_color) {
        queue!(out, SetBackgroundColor(color))?;
    }
    Ok(())
}

fn to_crossterm_color(color: Color) -> Option<CrosstermColor> {
    Some(match color {
        Color::Reset => return None,
        Color::Black => CrosstermColor::Black,
        Color::Red => CrosstermColor::DarkRed,
        Color::Green => CrosstermColor::DarkGreen,
        Color::Yellow => CrosstermColor::DarkYellow,
        Color::Blue => CrosstermColor::DarkBlue,
        Color::Magenta => CrosstermColor::DarkMagenta,
        Color::Cyan => CrosstermColor::DarkCyan,
        Color::Gray => CrosstermColor::Grey,
        Color::DarkGray => CrosstermColor::DarkGrey,
        Color::LightRed => CrosstermColor::Red,
        Color::LightGreen => CrosstermColor::Green,
        Color::LightYellow => CrosstermColor::Yellow,
        Color::LightBlue => CrosstermColor::Blue,
        Color::LightMagenta => CrosstermColor::Magenta,
        Color::LightCyan => CrosstermColor::Cyan,
        Color::White => CrosstermColor::White,
        Color::Indexed(index) => CrosstermColor::AnsiValue(index),
        Color::Rgb(red, green, blue) => CrosstermColor::Rgb {
            r: red,
            g: green,
            b: blue,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(character: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL)
    }

    fn type_text(message_box: &mut MessageBox, text: &str) {
        for character in text.chars() {
            assert_eq!(
                message_box.handle_key(key(KeyCode::Char(character))),
                MessageAction::Stay
            );
        }
    }

    fn buffer_lines(buffer: &Buffer) -> Vec<String> {
        (buffer.area.y..buffer.area.y + buffer.area.height)
            .map(|row| {
                (buffer.area.x..buffer.area.x + buffer.area.width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn typing_editing_and_submitting() {
        let mut message_box = MessageBox::new("worker");
        type_text(&mut message_box, "hello wrld");
        assert_eq!(message_box.handle_key(ctrl('b')), MessageAction::Stay);
        assert_eq!(
            message_box.handle_key(key(KeyCode::Left)),
            MessageAction::Stay
        );
        assert_eq!(
            message_box.handle_key(key(KeyCode::Left)),
            MessageAction::Stay
        );
        assert_eq!(
            message_box.handle_key(key(KeyCode::Char('o'))),
            MessageAction::Stay
        );
        assert_eq!(message_box.text(), "hello world");

        assert_eq!(
            message_box.handle_key(key(KeyCode::End)),
            MessageAction::Stay
        );
        assert_eq!(message_box.handle_key(ctrl('w')), MessageAction::Stay);
        assert_eq!(message_box.text(), "hello ");
        type_text(&mut message_box, "again");
        assert_eq!(message_box.handle_key(ctrl('a')), MessageAction::Stay);
        assert_eq!(message_box.handle_key(ctrl('d')), MessageAction::Stay);
        assert_eq!(
            message_box.handle_key(key(KeyCode::Char('H'))),
            MessageAction::Stay
        );
        assert_eq!(
            message_box.handle_key(key(KeyCode::Enter)),
            MessageAction::Submit("Hello again".to_owned())
        );
    }

    #[test]
    fn cancel_and_empty_submit_send_nothing() {
        let mut message_box = MessageBox::new("worker");
        assert_eq!(
            message_box.handle_key(key(KeyCode::Enter)),
            MessageAction::Cancel
        );
        type_text(&mut message_box, "   ");
        assert_eq!(
            message_box.handle_key(key(KeyCode::Enter)),
            MessageAction::Cancel
        );
        type_text(&mut message_box, "draft");
        assert_eq!(
            message_box.handle_key(key(KeyCode::Esc)),
            MessageAction::Cancel
        );
        assert_eq!(message_box.handle_key(ctrl('c')), MessageAction::Cancel);
    }

    #[test]
    fn drawer_renders_prompt_divider_and_footer_with_readable_contrast() {
        let mut message_box = MessageBox::new("worker");
        type_text(&mut message_box, "check tests");
        let (body, drawer) = message_box.split(Rect::new(0, 0, 50, 20));
        assert_eq!(body.height, 16);
        assert_eq!(drawer, Rect::new(0, 16, 50, DRAWER_HEIGHT));

        let mut buffer = Buffer::empty(drawer);
        message_box.render_drawer(&mut buffer, drawer);
        let lines = buffer_lines(&buffer);
        assert!(lines[1].contains("message worker"));
        assert!(lines[1].contains("check tests▏"));
        assert!(lines[3].contains("enter send · esc cancel"));

        // Typed character foreground must never equal the surface background.
        let prompt_width = message_box.prefix().chars().count() as u16;
        let typed_cell = &buffer[(drawer.x + 1 + prompt_width, drawer.y + 1)];
        assert_eq!(typed_cell.symbol(), "c");
        assert_ne!(typed_cell.style().fg, Some(Color::Black));
    }

    #[test]
    fn long_input_wraps_grows_drawer_and_moves_vertically() {
        let mut message_box = MessageBox::new("worker");
        type_text(
            &mut message_box,
            "this one looks good, but we need proper line wrapping and growth",
        );
        let height = message_box.drawer_height(44);
        assert!(height > DRAWER_HEIGHT, "height should grow: {height}");
        let area = Rect::new(0, 0, 44, height);
        let mut buffer = Buffer::empty(area);
        message_box.render_drawer(&mut buffer, area);
        let rendered = buffer_lines(&buffer).join("\n");
        assert!(rendered.contains("this one looks"), "{rendered}");
        assert!(rendered.contains("growth▏"), "{rendered}");

        let before = message_box.cursor();
        assert_eq!(
            message_box.handle_key(key(KeyCode::Up)),
            MessageAction::Stay
        );
        assert!(message_box.cursor() < before);
    }
}
