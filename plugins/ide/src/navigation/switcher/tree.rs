use std::collections::HashSet;
use std::io;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, List, ListState, Paragraph};
use tx_client::palette::{ACCENT, ON_ACCENT, palette};

use super::instances::{Instance, View};

struct Row<'a> {
    instance: &'a Instance,
    view: Option<&'a View>,
    title: String,
}

impl<'a> Row<'a> {
    fn line(&self, number: usize, expanded: &HashSet<u32>) -> Line<'static> {
        let key = if number < 10 {
            format!("({number})")
        } else {
            "   ".into()
        };
        let branch = if self.view.is_some() {
            "   "
        } else if self.instance.views.is_empty() {
            " · "
        } else if expanded.contains(&self.instance.server) {
            " - "
        } else {
            " + "
        };
        let line = Line::from(format!("{key}{branch}{}", self.title));
        if self.view.is_none() {
            line.bold()
        } else {
            line
        }
    }

    fn target(&self) -> Option<(&'a Instance, &'a View)> {
        let view = self.view.or_else(|| self.instance.landing())?;
        Some((self.instance, view))
    }
}

fn rows<'a>(instances: &'a [Instance], current: &str) -> Vec<Row<'a>> {
    let mut rows = Vec::new();
    let temporary = std::env::temp_dir();
    for (index, instance) in instances.iter().enumerate() {
        let count = instance.views.len();
        if index != 0 {
            let noun = if count == 1 { "view" } else { "views" };
            let label = instance.label();
            let label = match std::path::Path::new(label).strip_prefix(&temporary) {
                Ok(path) if temporary.as_os_str().len() > "$TMPDIR".len() => {
                    format!("$TMPDIR/{}", path.display())
                }
                _ => label.to_owned(),
            };
            let mut title = format!("{label}  {count} {noun}");
            if let Some(view) = instance.landing() {
                title.push_str(&format!("  → {}", view.name));
            }
            rows.push(Row {
                instance,
                view: None,
                title,
            });
        } else if count == 0 {
            rows.push(Row {
                instance,
                view: None,
                title: "No local views".into(),
            });
        }
        for (number, view) in instance.views.iter().enumerate() {
            let branch = if index == 0 {
                ""
            } else if number + 1 == count {
                "└─ "
            } else {
                "├─ "
            };
            let marker = if index == 0 && view.name == current {
                "*"
            } else {
                ""
            };
            let attached = if view.attached { " (attached)" } else { "" };
            rows.push(Row {
                instance,
                view: Some(view),
                title: format!(
                    "{branch}{}{marker}  {}  {}w{attached}",
                    view.name, view.kind, view.windows
                ),
            });
        }
    }
    rows
}

const HELP: &str = " ↑↓ move   +/− tree   Tab instance   ^S search   n/N repeat   v preview   Enter switch   q cancel";

fn find(rows: &[Row<'_>], selected: usize, query: &str, backwards: bool) -> Option<usize> {
    (1..=rows.len())
        .map(|step| {
            let offset = if backwards { rows.len() - step } else { step };
            (selected + offset) % rows.len()
        })
        .find(|&index| {
            let item = &rows[index];
            let name = item.view.map_or(item.instance.label(), |view| &view.name);
            name.to_lowercase().contains(query)
        })
}

pub(super) fn choose<'a>(
    instances: &'a [Instance],
    current: &str,
) -> io::Result<Option<(&'a Instance, &'a View)>> {
    let rows = rows(instances, current);
    let local_count = instances[0].views.len().max(1);
    let mut expanded = HashSet::new();
    let mut selected = rows
        .iter()
        .position(|row| {
            row.instance.server == instances[0].server
                && row.view.is_some_and(|view| view.name == current)
        })
        .unwrap_or(0);
    let mut state = ListState::default();
    let mut preview = true;
    let mut captured = None;
    let mut capture = String::new();
    let mut search = None::<String>;
    let mut query = String::new();
    let mut message = String::new();

    ratatui::run(|terminal| {
        loop {
            let visible: Vec<_> = rows
                .iter()
                .enumerate()
                .filter(|(index, row)| {
                    *index < local_count
                        || row.view.is_none()
                        || expanded.contains(&row.instance.server)
                })
                .map(|(index, _)| index)
                .collect();
            let position = visible.iter().position(|index| *index == selected).unwrap();
            // The section heading is neither a destination nor a numbered shortcut.
            state.select(Some(position + usize::from(position >= local_count)));
            let row = &rows[selected];
            let instance = row.instance;
            let target = row.target();
            // Typing in the search prompt should not spawn tmux once per character.
            if preview && captured != Some(selected) {
                capture = match target {
                    Some((server, view)) => server
                        .preview(view)
                        .unwrap_or_else(|| "Preview unavailable".into()),
                    None => "No open views on this instance.".into(),
                };
                captured = Some(selected);
            }
            let footer = match (&search, target) {
                (Some(text), _) => format!("Search: {text}█"),
                (None, _) if !message.is_empty() => message.clone(),
                (None, None) => " No views   │   Tab instance   q cancel".into(),
                (None, Some((_, view))) if instance.server != instances[0].server => {
                    let prefix = &view.prefix;
                    if instance.switch_key.is_empty() {
                        format!(
                            " {prefix} d returns here   ·   No switcher there   │   Enter switch   q cancel"
                        )
                    } else {
                        format!(
                            " {prefix} {} opens the tree there   │   +/− tree   Tab instance   Enter switch   q cancel",
                            instance.switch_key
                        )
                    }
                }
                _ => HELP.into(),
            };
            terminal.draw(|frame| {
                let area = frame.area();
                let height = if preview && area.height >= 8 {
                    area.height / 2
                } else {
                    0
                };
                let [tree, pane, help] = Layout::vertical([
                    Constraint::Fill(1),
                    Constraint::Length(height),
                    Constraint::Length(1),
                ])
                .areas(area);
                let mut lines = Vec::new();
                for (number, &index) in visible.iter().enumerate() {
                    if number == local_count {
                        lines.push(Line::from(" Other instances").fg(palette(ACCENT)).bold());
                    }
                    lines.push(rows[index].line(number, &expanded));
                }
                let highlight = Style::new().bg(palette(ACCENT)).fg(palette(ON_ACCENT));
                frame.render_stateful_widget(
                    // Leave room to see the children when expanding the last visible row.
                    List::new(lines)
                        .scroll_padding(2)
                        .highlight_style(highlight),
                    tree,
                    &mut state,
                );
                frame.render_widget(Paragraph::new(footer).reversed(), help);
                if height > 0 {
                    let content = capture.trim_end();
                    let offset = content
                        .lines()
                        .count()
                        .saturating_sub(usize::from(height - 1));
                    let title = target.map_or("No views", |(_, view)| view.name.as_str());
                    let panel = Block::new()
                        .borders(Borders::TOP)
                        .title(format!(" {title} "));
                    frame.render_widget(
                        Paragraph::new(content)
                            .scroll((offset as u16, 0))
                            .block(panel),
                        pane,
                    );
                }
            })?;
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            message.clear();
            let mut repeat = None;
            if let Some(text) = &mut search {
                match key.code {
                    KeyCode::Esc => search = None,
                    KeyCode::Backspace => {
                        text.pop();
                    }
                    KeyCode::Char(character) => text.push(character),
                    KeyCode::Enter => {
                        query = text.to_lowercase();
                        search = None;
                        repeat = Some(false);
                    }
                    _ => {}
                }
            } else {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => return Ok(None),
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Ok(None);
                    }
                    KeyCode::Enter if target.is_some() => return Ok(target),
                    KeyCode::Char(digit @ '0'..='9') => {
                        if let Some(&index) = visible.get((digit as u8 - b'0') as usize)
                            && let Some(choice) = rows[index].target()
                        {
                            return Ok(Some(choice));
                        }
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        selected = visible[(position + visible.len() - 1) % visible.len()]
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        selected = visible[(position + 1) % visible.len()]
                    }
                    KeyCode::Tab => {
                        selected = rows
                            .iter()
                            .enumerate()
                            .skip(selected + 1)
                            .find(|(_, item)| item.view.is_none())
                            .map_or(0, |(index, _)| index);
                    }
                    KeyCode::Right | KeyCode::Char('+') if selected >= local_count => {
                        expanded.insert(instance.server);
                    }
                    KeyCode::Left | KeyCode::Char('-') if selected >= local_count => {
                        expanded.remove(&instance.server);
                        selected = rows
                            .iter()
                            .position(|item| item.instance.server == instance.server)
                            .unwrap();
                    }
                    KeyCode::Char('v') => preview = !preview,
                    KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        search = Some(String::new())
                    }
                    KeyCode::Char('/') => search = Some(String::new()),
                    KeyCode::Char('n') => repeat = Some(false),
                    KeyCode::Char('N') => repeat = Some(true),
                    _ => {}
                }
            }
            if let Some(backwards) = repeat
                && !query.is_empty()
            {
                let found = find(&rows, selected, &query, backwards);
                if let Some(index) = found {
                    selected = index;
                    if index >= local_count && rows[index].view.is_some() {
                        expanded.insert(rows[index].instance.server);
                    }
                } else {
                    message = format!("No match for {query}");
                }
            }
        }
    })
}
