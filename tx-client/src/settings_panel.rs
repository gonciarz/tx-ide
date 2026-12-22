//! The settings panel a tool opens with `C`, a drawer over the bottom of its screen: every
//! declared [`Setting`] under its section, the saved value beside it and the cursor row's
//! description below. Changes made here are lasting:
//! the panel hands each override back as [`Action::Set`] and each return to a default as
//! [`Action::Reset`], so `config.yaml` keeps only overrides. A change the tool could not save
//! is shown above the description ([`Panel::error`]) until the next key.
//!
//! Keys: j/k move; space flips a toggle or steps a choice, h/l step a choice back or forward;
//! on a several-choices row space opens its checklist (space checks, Enter or Esc go back);
//! d restores the default; e edits the file by hand; Enter, Esc, `C` or q close.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui_core::buffer::Buffer;
use ratatui_core::layout::Rect;
use ratatui_core::style::{Modifier, Style};
use serde_json::Value;

use crate::settings::{Kind, Setting, Values, display, value_of};
use crate::theme::{Role, Theme, active};

const HINT: &str = "j/k move  space change  h/l step  d default  e edit file  Enter/Esc close";
const LIST_HINT: &str = "j/k move  space check  Esc back";
const LABEL_WIDTH: usize = 22;

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Stay,
    Close,
    /// Save `key: value` and apply it.
    Set(&'static str, Value),
    /// Remove `key` from `config.yaml` and restore its default.
    Reset(&'static str),
    /// Suspend and open the config file in the operator's editor.
    Edit,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Panel {
    /// Row index into the declared settings.
    pub cursor: usize,
    /// The open checklist of a several-choices row: the cursor among its options.
    pub list: Option<usize>,
    /// Why the last change did not land, a line each: the error, then what to write by hand
    /// ([`crate::settings::Store::by_hand`]). The tool sets it, and the next key clears it.
    pub error: Vec<String>,
}

fn options(setting: &Setting) -> &[String] {
    match &setting.kind {
        Kind::Toggle => &[],
        Kind::Choice(options) | Kind::Several(options) => options,
    }
}

fn set_or_reset(setting: &Setting, next: Value) -> Action {
    if next == setting.default {
        Action::Reset(setting.key)
    } else {
        Action::Set(setting.key, next)
    }
}

/// The checklist's rows: the declared options, then any value saved outside them.
fn checklist(setting: &Setting, value: &Value) -> Vec<String> {
    let mut rows = options(setting).to_vec();
    for item in value.as_array().into_iter().flatten() {
        let item = item
            .as_str()
            .expect("several choices are strings")
            .to_owned();
        if !rows.contains(&item) {
            rows.push(item);
        }
    }
    rows
}

impl Panel {
    pub fn handle_key(&mut self, key: KeyEvent, settings: &[Setting], values: &Values) -> Action {
        self.error.clear();
        let setting = &settings[self.cursor];
        let value = value_of(settings, values, setting.key);
        if let Some(position) = self.list {
            let rows = checklist(setting, value);
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => self.list = None,
                KeyCode::Char('j') | KeyCode::Down => {
                    self.list = Some((position + 1).min(rows.len().saturating_sub(1)));
                }
                KeyCode::Char('k') | KeyCode::Up => self.list = Some(position.saturating_sub(1)),
                KeyCode::Char(' ') if !rows.is_empty() => {
                    let item = Value::String(rows[position].clone());
                    let mut chosen = value.as_array().cloned().unwrap_or_default();
                    match chosen.iter().position(|existing| *existing == item) {
                        Some(index) => {
                            chosen.remove(index);
                        }
                        None => chosen.push(item),
                    }
                    return set_or_reset(setting, Value::Array(chosen));
                }
                _ => {}
            }
            return Action::Stay;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q' | 'C') => Action::Close,
            KeyCode::Char('j') | KeyCode::Down => {
                self.cursor = (self.cursor + 1).min(settings.len() - 1);
                Action::Stay
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.cursor = self.cursor.saturating_sub(1);
                Action::Stay
            }
            KeyCode::Char('e') => Action::Edit,
            KeyCode::Char('d') if values.contains_key(setting.key) => Action::Reset(setting.key),
            KeyCode::Char(' ') | KeyCode::Char('l') | KeyCode::Right => {
                self.change(setting, value, 1)
            }
            KeyCode::Char('h') | KeyCode::Left => self.change(setting, value, -1),
            _ => Action::Stay,
        }
    }

    fn change(&mut self, setting: &Setting, value: &Value, step: i64) -> Action {
        match &setting.kind {
            Kind::Toggle => {
                set_or_reset(setting, Value::Bool(!value.as_bool().expect("a bool")))
            }
            Kind::Choice(options) => {
                let count = options.len() as i64;
                let next = match options
                    .iter()
                    .position(|option| Some(option.as_str()) == value.as_str())
                {
                    Some(current) => (current as i64 + step).rem_euclid(count),
                    // a value written by hand: the first option either way
                    None => 0,
                } as usize;
                set_or_reset(setting, Value::String(options[next].clone()))
            }
            Kind::Several(_) if step > 0 => {
                self.list = Some(0);
                Action::Stay
            }
            Kind::Several(_) => Action::Stay,
        }
    }

    /// The panel's text rows: section headings, settings and an open checklist's options,
    /// each with its style and whether the cursor is on it.
    fn lines(
        &self,
        settings: &[Setting],
        values: &Values,
        notes: &BTreeMap<&str, String>,
        theme: &Theme,
    ) -> Vec<(String, Style, bool)> {
        let text = theme.style(Role::Text);
        let heading = theme.style(Role::Accent).add_modifier(Modifier::BOLD);
        let mut lines = Vec::new();
        let mut section = "";
        for (index, setting) in settings.iter().enumerate() {
            if setting.section != section {
                section = setting.section;
                lines.push((section.to_uppercase(), heading, false));
            }
            let value = value_of(settings, values, setting.key);
            let mut row = format!(
                "  {:<width$} {}",
                setting.label,
                display(value),
                width = LABEL_WIDTH
            );
            if let Some(note) = notes.get(setting.key) {
                row.push_str(&format!("   this run: {note}"));
            }
            let style = if *value != setting.default {
                text.add_modifier(Modifier::BOLD)
            } else {
                text
            };
            lines.push((row, style, index == self.cursor && self.list.is_none()));
            if index == self.cursor
                && let Some(position) = self.list
            {
                let chosen = value.as_array().cloned().unwrap_or_default();
                for (option_index, option) in checklist(setting, value).iter().enumerate() {
                    let mark = if chosen.contains(&Value::String(option.clone())) {
                        "[x]"
                    } else {
                        "[ ]"
                    };
                    lines.push((
                        format!("      {mark} {option}"),
                        text,
                        option_index == position,
                    ));
                }
            }
        }
        lines
    }

    /// Rows the panel needs to show everything: the title rule, its rows, a blank, the error
    /// if there is one, the description and the key hint.
    pub fn height(
        &self,
        settings: &[Setting],
        values: &Values,
        notes: &BTreeMap<&str, String>,
    ) -> u16 {
        (self.lines(settings, values, notes, active()).len() + self.error.len()) as u16 + 4
    }

    /// Draw the panel over all of `area` (a tool gives it the bottom of its screen): a rule
    /// carrying the title, the rows, then the error of a change that did not land, the cursor
    /// row's description and the key hint.
    /// `notes` marks a setting whose value for this run differs from the saved one (a key or
    /// a flag changed it).
    pub fn render(
        &self,
        buffer: &mut Buffer,
        area: Rect,
        title: &str,
        settings: &[Setting],
        values: &Values,
        notes: &BTreeMap<&str, String>,
    ) {
        self.render_with_theme(buffer, area, title, settings, values, notes, active());
    }

    #[allow(clippy::too_many_arguments)]
    fn render_with_theme(
        &self,
        buffer: &mut Buffer,
        area: Rect,
        title: &str,
        settings: &[Setting],
        values: &Values,
        notes: &BTreeMap<&str, String>,
        theme: &Theme,
    ) {
        if area.height < 4 {
            return;
        }
        let muted = theme.style(Role::Muted);
        let heading = theme.style(Role::Accent).add_modifier(Modifier::BOLD);
        let surface = theme.surface_style();
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                if let Some(cell) = buffer.cell_mut((x, y)) {
                    cell.reset();
                    cell.set_style(surface);
                }
            }
        }
        for x in area.x..area.x + area.width {
            buffer.set_string(x, area.y, "─", theme.style(Role::Rule));
        }
        buffer.set_stringn(
            area.x + 1,
            area.y,
            format!(" {title} "),
            usize::from(area.width.saturating_sub(2)),
            heading,
        );

        let lines = self.lines(settings, values, notes, theme);
        let inner_width = usize::from(area.width.saturating_sub(2));
        let room = usize::from(area.height - 4).saturating_sub(self.error.len());
        // keep the cursor row (or the open checklist's row) in view
        let focus = lines
            .iter()
            .position(|(_, _, focused)| *focused)
            .unwrap_or(0);
        let scroll = focus.saturating_sub(room.saturating_sub(1));
        // the cursor row: a `›` in its indent and bold text, no fill
        let marker = theme.style(Role::Accent).add_modifier(Modifier::BOLD);
        for (offset, (line, style, focused)) in lines.iter().skip(scroll).take(room).enumerate() {
            let y = area.y + 1 + offset as u16;
            if *focused {
                buffer.set_stringn(
                    area.x + 1,
                    y,
                    line,
                    inner_width,
                    style.add_modifier(Modifier::BOLD),
                );
                let indent = line.len() - line.trim_start().len();
                buffer.set_string(area.x + 1 + indent as u16 - 2, y, "›", marker);
            } else {
                buffer.set_stringn(area.x + 1, y, line, inner_width, *style);
            }
        }
        let bottom = area.y + area.height - 1;
        let failed = theme.style(Role::Failed);
        // the error sits just above the description; a drawer too short for it keeps its rule
        for (line, y) in self.error.iter().rev().zip((area.y + 1..bottom - 1).rev()) {
            buffer.set_stringn(area.x + 1, y, line, inner_width, failed);
        }
        let description = settings[self.cursor].description;
        let hint = if self.list.is_some() { LIST_HINT } else { HINT };
        buffer.set_stringn(area.x + 1, bottom - 1, description, inner_width, muted);
        buffer.set_stringn(area.x + 1, bottom, hint, inner_width, muted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_settings() -> Vec<Setting> {
        vec![
            Setting {
                key: "arrows",
                section: "view",
                label: "Arrows",
                description: "Show arrows.",
                kind: Kind::Toggle,
                default: Value::Bool(true),
            },
            Setting {
                key: "window",
                section: "view",
                label: "Window",
                description: "Observation window.",
                kind: Kind::Choice(vec!["30m".to_owned(), "1h".to_owned()]),
                default: Value::from("30m"),
            },
        ]
    }

    #[test]
    fn default_key_and_returning_to_default_emit_reset() {
        let settings = sample_settings();
        let mut panel = Panel::default();
        let mut saved = Values::new();

        // `d` does nothing when the key is not saved.
        assert_eq!(
            panel.handle_key(KeyEvent::from(KeyCode::Char('d')), &settings, &saved),
            Action::Stay
        );

        // Changing away from default sets; changing back resets.
        assert_eq!(
            panel.handle_key(KeyEvent::from(KeyCode::Char(' ')), &settings, &saved),
            Action::Set("arrows", Value::Bool(false))
        );
        saved.insert("arrows".to_owned(), Value::Bool(false));
        assert_eq!(
            panel.handle_key(KeyEvent::from(KeyCode::Char(' ')), &settings, &saved),
            Action::Reset("arrows")
        );
        assert_eq!(
            panel.handle_key(KeyEvent::from(KeyCode::Char('d')), &settings, &saved),
            Action::Reset("arrows")
        );

        // An error the tool reports lasts until the next key.
        panel.error = vec!["config.yaml: Permission denied".to_owned()];
        panel.handle_key(KeyEvent::from(KeyCode::Char('j')), &settings, &saved);
        assert!(panel.error.is_empty());
        panel.cursor = 0;

        // Even a redundant saved value equal to default is removable with `d`.
        saved.insert("window".to_owned(), Value::from("30m"));
        panel.cursor = 1;
        assert_eq!(
            panel.handle_key(KeyEvent::from(KeyCode::Char('d')), &settings, &saved),
            Action::Reset("window")
        );
    }

    fn text_rows(buffer: &Buffer) -> Vec<String> {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn a_change_that_did_not_land_is_shown_above_the_description() {
        let settings = sample_settings();
        let saved = Values::new();
        let notes = BTreeMap::new();
        let mut panel = Panel::default();
        let quiet = panel.height(&settings, &saved, &notes);
        panel.error = vec![
            "/config/config.yaml: Permission denied (os error 13)".to_owned(),
            "to set it by hand, add: plugins: { timeline: { settings: { arrows: false } } }"
                .to_owned(),
        ];
        let height = panel.height(&settings, &saved, &notes);
        assert_eq!(height, quiet + 2);
        let area = Rect::new(0, 0, 100, height);
        let mut buffer = Buffer::empty(area);
        panel.render(&mut buffer, area, "Settings", &settings, &saved, &notes);
        let rows = text_rows(&buffer);
        assert_eq!(
            rows[3..],
            [
                "   Window                 30m",
                "",
                " /config/config.yaml: Permission denied (os error 13)",
                " to set it by hand, add: plugins: { timeline: { settings: { arrows: false } } }",
                " Show arrows.",
                &format!(" {HINT}"),
            ]
        );

        // a drawer cut short (half a small screen) keeps the error and gives up rows
        let area = Rect::new(0, 0, 100, 6);
        let mut buffer = Buffer::empty(area);
        panel.render(&mut buffer, area, "Settings", &settings, &saved, &notes);
        let rows = text_rows(&buffer);
        assert!(rows[0].contains("Settings"), "{rows:?}");
        assert!(rows[2].contains("Permission denied"), "{rows:?}");
        assert!(rows[3].contains("by hand"), "{rows:?}");
    }

    #[test]
    fn surface_fills_background_and_leaves_default_and_toggled_rows_readable() {
        use ratatui_core::style::Color;

        use crate::theme::{ColorDepth, Polarity};

        let settings = vec![
            Setting {
                key: "hide_inactive",
                section: "lanes",
                label: "Hide inactive",
                description: "Hide inactive lanes.",
                kind: Kind::Toggle,
                default: Value::Bool(false),
            },
            Setting {
                key: "arrows",
                section: "lanes",
                label: "Arrows",
                description: "Show arrows.",
                kind: Kind::Toggle,
                default: Value::Bool(true),
            },
        ];
        // One toggle changed away from its default (`on`), one left at default (`on`).
        let mut saved = Values::new();
        saved.insert("hide_inactive".to_owned(), Value::Bool(true));
        let notes = BTreeMap::new();
        let panel = Panel {
            cursor: 0,
            ..Panel::default()
        };

        for theme in [
            Theme::terminal(Polarity::Dark, ColorDepth::Truecolor),
            Theme::terminal(Polarity::Light, ColorDepth::Truecolor),
            Theme::terminal(Polarity::Unknown, ColorDepth::Truecolor),
            Theme::terminal(Polarity::Dark, ColorDepth::Ansi16),
            Theme::tokyo_night(ColorDepth::Truecolor),
            Theme::terminal(Polarity::Dark, ColorDepth::None),
        ] {
            let height = panel.height(&settings, &saved, &notes);
            let area = Rect::new(0, 0, 80, height);
            let mut buffer = Buffer::empty(area);
            panel.render_with_theme(
                &mut buffer,
                area,
                "Settings",
                &settings,
                &saved,
                &notes,
                &theme,
            );

            let expected_bg = theme
                .color(Role::Surface)
                .filter(|_| theme.has_fills())
                .unwrap_or(Color::Reset);

            // Row 2 is focused + toggled (`Hide inactive`), row 3 is unfocused + default (`Arrows`),
            // and the bottom two rows are description + hint. None may take `Role::Surface` as fg.
            for (label, row, role) in [
                ("toggled row", 2u16, Role::Text),
                ("default row", 3u16, Role::Text),
                ("description", height - 2, Role::Muted),
                ("hint", height - 1, Role::Muted),
            ] {
                let expected_fg = theme.color(role).unwrap_or(Color::Reset);
                let cell = &buffer[(3, row)];
                assert_eq!(
                    cell.fg, expected_fg,
                    "{} ({:?}/{:?}) {label}: unexpected fg",
                    theme.name, theme.polarity, theme.depth
                );
                assert_eq!(
                    cell.bg, expected_bg,
                    "{} ({:?}/{:?}) {label}: unexpected bg",
                    theme.name, theme.polarity, theme.depth
                );
                if theme.has_fills() {
                    assert_ne!(
                        Some(cell.fg),
                        theme.color(Role::Surface),
                        "{} ({:?}/{:?}) {label}: fg matched surface colour",
                        theme.name,
                        theme.polarity,
                        theme.depth
                    );
                }
            }
        }
    }
}
