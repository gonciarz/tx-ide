//! Standalone interactive capability matrix (`tx-harness ui`).
//!
//! Renders agents as columns and roles, tools, MCP servers, and skills as rows. Every toggle
//! writes directly to plain `agents/<name>.md` files (copy-on-write into `writable_root`), and
//! `e` drops straight into `$EDITOR` for editing prompts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::edit::{self, AgentListField};
use crate::{
    DefinitionChoice, Harness, HarnessError, McpServer, SkillProvider, is_bare_name, read_agent,
    read_skill,
};

const POLL_INTERVAL: Duration = Duration::from_millis(120);
const MIN_LABEL_WIDTH: usize = 18;
const MAX_LABEL_WIDTH: usize = 24;
const AGENT_COL_WIDTH: usize = 12;

/// Default built-in tool catalog shown immediately on startup before any optional `--tools-cmd`
/// finishes. Any tool referenced by an agent definition or reported by `--tools-cmd` is merged in.
const DEFAULT_TOOLS: &[(&str, &str)] = &[
    ("Bash", "Run shell commands"),
    ("Read", "Read files"),
    ("Edit", "Edit existing files"),
    ("Write", "Create or overwrite files"),
    ("Glob", "Find files by glob pattern"),
    ("Grep", "Search file contents"),
    ("Agent", "Spawn subagents"),
    ("WebFetch", "Fetch web pages"),
    ("WebSearch", "Search the web"),
    ("AskUserQuestion", "Ask the operator structured questions"),
    ("NotebookEdit", "Edit Jupyter notebooks"),
    ("TodoWrite", "Maintain a task checklist"),
];

/// Configuration for [`run`].
#[derive(Clone, Debug)]
pub struct UiOptions {
    pub harness: Harness,
    pub writable_root: PathBuf,
    /// Optional shell command (e.g. `tx harness ls tools`) run in the background to enrich the
    /// built-in tool list and MCP server tool listings without blocking startup.
    pub tools_command: Option<String>,
}

#[derive(Clone, Debug)]
struct AgentColumn {
    name: String,
    description: String,
    path: PathBuf,
    in_writable: bool,
    has_lower: bool,
    roles: Vec<String>,
    tools: Vec<String>,
    mcp_servers: Vec<String>,
    skills: Vec<String>,
    /// Skill name -> role name that grants it.
    inherited_skills: BTreeMap<String, String>,
    parse_error: Option<String>,
}

impl AgentColumn {
    fn origin_tag(&self) -> &'static str {
        if self.in_writable && self.has_lower {
            "override"
        } else if self.in_writable {
            "custom"
        } else {
            "default"
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SectionKind {
    Roles,
    Tools,
    Mcp,
    Skills,
}

impl SectionKind {
    fn title(self) -> &'static str {
        match self {
            SectionKind::Roles => "Roles",
            SectionKind::Tools => "Tools",
            SectionKind::Mcp => "MCP",
            SectionKind::Skills => "Skills",
        }
    }
}

#[derive(Clone, Debug)]
struct RowItem {
    section: SectionKind,
    name: String,
    description: String,
    provided_by: Option<SkillProvider>,
}

#[derive(Clone, Debug)]
enum MatrixRow {
    Section {
        kind: SectionKind,
        note: Option<String>,
    },
    Item(RowItem),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CellState {
    Direct,
    Inherited,
    Off,
}

#[derive(Clone, Debug, Default)]
struct ToolsDiscovery {
    builtin_tools: BTreeMap<String, String>,
    mcp_tools: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug)]
struct Snapshot {
    agents: Vec<AgentColumn>,
    roles: Vec<(String, String)>,
    mcp_servers: Vec<(String, String)>,
    skills: Vec<(String, String, Option<SkillProvider>)>,
    /// Extra tools found across agent definitions beyond `DEFAULT_TOOLS`.
    discovered_tools: BTreeMap<String, String>,
    mcp_tools: BTreeMap<String, Vec<String>>,
    check_summary: Result<String, Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Mode {
    Normal,
    Filter,
    NewName(String),
    NewClone { name: String, base: String },
    ConfirmReset(String),
    ConfirmDelete(String),
    Overlay {
        title: String,
        lines: Vec<String>,
        scroll: usize,
    },
}

struct StatusMessage {
    text: String,
    is_error: bool,
}

struct App {
    options: UiOptions,
    snapshot: Snapshot,
    rows: Vec<MatrixRow>,
    selected_row: usize,
    selected_agent: usize,
    row_scroll: usize,
    col_scroll: usize,
    filter: String,
    show_all_skills: bool,
    mode: Mode,
    status: Option<StatusMessage>,
    tools_rx: Option<Receiver<ToolsDiscovery>>,
    should_quit: bool,
}

impl App {
    fn new(options: UiOptions) -> Result<Self, HarnessError> {
        let tools_rx = options.tools_command.clone().map(spawn_tools_discovery);
        let snapshot = load_snapshot(&options.harness, &options.writable_root, None)?;
        let mut app = Self {
            options,
            snapshot,
            rows: Vec::new(),
            selected_row: 0,
            selected_agent: 0,
            row_scroll: 0,
            col_scroll: 0,
            filter: String::new(),
            show_all_skills: false,
            mode: Mode::Normal,
            status: None,
            tools_rx,
            should_quit: false,
        };
        app.rebuild_rows(None);
        Ok(app)
    }

    fn set_status(&mut self, text: impl Into<String>, is_error: bool) {
        self.status = Some(StatusMessage {
            text: text.into(),
            is_error,
        });
    }

    fn reload(&mut self, focus_agent: Option<&str>) {
        let previous_agent = focus_agent
            .map(str::to_owned)
            .or_else(|| self.focused_agent().map(|agent| agent.name.clone()));
        let previous_item = self
            .focused_item()
            .map(|item| (item.section, item.name.clone()));
        let existing_discovery = ToolsDiscovery {
            builtin_tools: self.snapshot.discovered_tools.clone(),
            mcp_tools: self.snapshot.mcp_tools.clone(),
        };
        match load_snapshot(
            &self.options.harness,
            &self.options.writable_root,
            Some(&existing_discovery),
        ) {
            Ok(snapshot) => {
                self.snapshot = snapshot;
                if let Some(name) = previous_agent
                    && let Some(index) = self
                        .snapshot
                        .agents
                        .iter()
                        .position(|agent| agent.name == name)
                {
                    self.selected_agent = index;
                } else if !self.snapshot.agents.is_empty()
                    && self.selected_agent >= self.snapshot.agents.len()
                {
                    self.selected_agent = self.snapshot.agents.len() - 1;
                } else if self.snapshot.agents.is_empty() {
                    self.selected_agent = 0;
                }
                self.rebuild_rows(previous_item.as_ref().map(|(section, name)| (*section, name.as_str())));
            }
            Err(error) => self.set_status(error.to_string(), true),
        }
    }

    fn poll_tools_discovery(&mut self) {
        let Some(receiver) = &self.tools_rx else {
            return;
        };
        if let Ok(discovery) = receiver.try_recv() {
            self.tools_rx = None;
            let previous_item = self
                .focused_item()
                .map(|item| (item.section, item.name.clone()));
            for (name, description) in discovery.builtin_tools {
                self.snapshot.discovered_tools.insert(name, description);
            }
            self.snapshot.mcp_tools = discovery.mcp_tools;
            self.rebuild_rows(
                previous_item
                    .as_ref()
                    .map(|(section, name)| (*section, name.as_str())),
            );
        }
    }

    fn rebuild_rows(&mut self, keep_selection: Option<(SectionKind, &str)>) {
        let filter_lower = self.filter.trim().to_ascii_lowercase();
        let filtering = !filter_lower.is_empty();
        let matches_filter = |name: &str, description: &str| -> bool {
            if !filtering {
                return true;
            }
            name.to_ascii_lowercase().contains(&filter_lower)
                || description.to_ascii_lowercase().contains(&filter_lower)
        };

        let mut rows = Vec::new();

        // Roles
        let roles: Vec<RowItem> = self
            .snapshot
            .roles
            .iter()
            .filter(|(name, description)| matches_filter(name, description))
            .map(|(name, description)| RowItem {
                section: SectionKind::Roles,
                name: name.clone(),
                description: description.clone(),
                provided_by: None,
            })
            .collect();
        if !roles.is_empty() {
            rows.push(MatrixRow::Section {
                kind: SectionKind::Roles,
                note: None,
            });
            rows.extend(roles.into_iter().map(MatrixRow::Item));
        }

        // Tools
        let tools: Vec<RowItem> = self
            .snapshot
            .discovered_tools
            .iter()
            .filter(|(name, description)| matches_filter(name, description))
            .map(|(name, description)| RowItem {
                section: SectionKind::Tools,
                name: name.clone(),
                description: description.clone(),
                provided_by: None,
            })
            .collect();
        if !tools.is_empty() {
            rows.push(MatrixRow::Section {
                kind: SectionKind::Tools,
                note: None,
            });
            rows.extend(tools.into_iter().map(MatrixRow::Item));
        }

        // MCP servers
        let mcps: Vec<RowItem> = self
            .snapshot
            .mcp_servers
            .iter()
            .filter(|(name, description)| matches_filter(name, description))
            .map(|(name, description)| RowItem {
                section: SectionKind::Mcp,
                name: name.clone(),
                description: description.clone(),
                provided_by: None,
            })
            .collect();
        if !mcps.is_empty() {
            rows.push(MatrixRow::Section {
                kind: SectionKind::Mcp,
                note: None,
            });
            rows.extend(mcps.into_iter().map(MatrixRow::Item));
        }

        // Skills (hide unused engine-provided reference stubs unless `show_all_skills` or filtering)
        let used_skills: BTreeSet<&str> = self
            .snapshot
            .agents
            .iter()
            .flat_map(|agent| {
                agent
                    .skills
                    .iter()
                    .map(String::as_str)
                    .chain(agent.inherited_skills.keys().map(String::as_str))
            })
            .collect();
        let total_skills = self.snapshot.skills.len();
        let skills: Vec<RowItem> = self
            .snapshot
            .skills
            .iter()
            .filter(|(name, description, provided_by)| {
                let visible_by_default =
                    provided_by.is_none() || used_skills.contains(name.as_str());
                (self.show_all_skills || filtering || visible_by_default)
                    && matches_filter(name, description)
            })
            .map(|(name, description, provided_by)| RowItem {
                section: SectionKind::Skills,
                name: name.clone(),
                description: description.clone(),
                provided_by: *provided_by,
            })
            .collect();
        if !skills.is_empty() {
            let note = if !filtering && !self.show_all_skills && skills.len() < total_skills {
                Some(format!(
                    "{} of {} · press a for all",
                    skills.len(),
                    total_skills
                ))
            } else {
                Some(format!("{total_skills}"))
            };
            rows.push(MatrixRow::Section {
                kind: SectionKind::Skills,
                note,
            });
            rows.extend(skills.into_iter().map(MatrixRow::Item));
        }

        self.rows = rows;

        if let Some((target_section, target_name)) = keep_selection
            && let Some(index) = self.rows.iter().position(|row| match row {
                MatrixRow::Item(item) => item.section == target_section && item.name == target_name,
                MatrixRow::Section { .. } => false,
            })
        {
            self.selected_row = index;
            return;
        }
        self.selected_row = self.first_item_row().unwrap_or(0);
    }

    fn first_item_row(&self) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| matches!(row, MatrixRow::Item(_)))
    }

    fn last_item_row(&self) -> Option<usize> {
        self.rows
            .iter()
            .rposition(|row| matches!(row, MatrixRow::Item(_)))
    }

    fn focused_item(&self) -> Option<&RowItem> {
        match self.rows.get(self.selected_row)? {
            MatrixRow::Item(item) => Some(item),
            MatrixRow::Section { .. } => None,
        }
    }

    fn focused_agent(&self) -> Option<&AgentColumn> {
        self.snapshot.agents.get(self.selected_agent)
    }

    fn cell_state(&self, agent: &AgentColumn, item: &RowItem) -> CellState {
        match item.section {
            SectionKind::Roles => {
                if agent.roles.iter().any(|name| name == &item.name) {
                    CellState::Direct
                } else {
                    CellState::Off
                }
            }
            SectionKind::Tools => {
                if agent.tools.iter().any(|name| name == &item.name) {
                    CellState::Direct
                } else {
                    CellState::Off
                }
            }
            SectionKind::Mcp => {
                if agent.mcp_servers.iter().any(|name| name == &item.name) {
                    CellState::Direct
                } else {
                    CellState::Off
                }
            }
            SectionKind::Skills => {
                if agent.skills.iter().any(|name| name == &item.name) {
                    CellState::Direct
                } else if agent.inherited_skills.contains_key(&item.name) {
                    CellState::Inherited
                } else {
                    CellState::Off
                }
            }
        }
    }

    fn move_row(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let mut cursor = self.selected_row as isize;
        let step = if delta >= 0 { 1 } else { -1 };
        let mut remaining = delta.abs();
        while remaining > 0 {
            let next = cursor + step;
            if next < 0 || next >= self.rows.len() as isize {
                break;
            }
            cursor = next;
            if matches!(self.rows[cursor as usize], MatrixRow::Item(_)) {
                self.selected_row = cursor as usize;
                remaining -= 1;
            }
        }
    }

    fn move_section(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let section_starts: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| match row {
                MatrixRow::Section { .. } => self
                    .rows
                    .get(index + 1)
                    .filter(|next| matches!(next, MatrixRow::Item(_)))
                    .map(|_| index + 1),
                MatrixRow::Item(_) => None,
            })
            .collect();
        if section_starts.is_empty() {
            return;
        }
        let current_section = section_starts
            .iter()
            .rposition(|&start| start <= self.selected_row)
            .unwrap_or(0);
        let len = section_starts.len() as isize;
        let next = ((current_section as isize + delta).rem_euclid(len)) as usize;
        self.selected_row = section_starts[next];
    }

    fn move_agent(&mut self, delta: isize) {
        if self.snapshot.agents.is_empty() {
            return;
        }
        let last = self.snapshot.agents.len().saturating_sub(1) as isize;
        let next = (self.selected_agent as isize + delta).clamp(0, last) as usize;
        self.selected_agent = next;
    }

    fn toggle_focused_cell(&mut self) {
        let Some(agent) = self.focused_agent().cloned() else {
            return;
        };
        let Some(item) = self.focused_item().cloned() else {
            return;
        };
        if let Some(error) = &agent.parse_error {
            self.set_status(
                format!("cannot toggle {}: file has error ({error}) — press e to fix", agent.name),
                true,
            );
            return;
        }

        if item.section == SectionKind::Skills
            && !agent.skills.iter().any(|name| name == &item.name)
            && let Some(role) = agent.inherited_skills.get(&item.name)
        {
            self.set_status(
                format!(
                    "{} is inherited from role {role} — toggle {role} above to change it",
                    item.name
                ),
                false,
            );
            return;
        }

        let (field, mut values) = match item.section {
            SectionKind::Roles => (AgentListField::Roles, agent.roles.clone()),
            SectionKind::Tools => (AgentListField::Tools, agent.tools.clone()),
            SectionKind::Mcp => (AgentListField::McpServers, agent.mcp_servers.clone()),
            SectionKind::Skills => (AgentListField::Skills, agent.skills.clone()),
        };

        let enabled;
        if let Some(position) = values.iter().position(|name| name == &item.name) {
            values.remove(position);
            enabled = false;
        } else {
            values.push(item.name.clone());
            enabled = true;
        }

        match edit::set_agent_list(
            &self.options.harness,
            &self.options.writable_root,
            &agent.name,
            field,
            &values,
        ) {
            Ok(written) => {
                let action = if enabled { "enabled" } else { "disabled" };
                self.reload(Some(&agent.name));
                self.set_status(
                    format!(
                        "{action} {} on {} → {}",
                        item.name,
                        agent.name,
                        compact_path(&written)
                    ),
                    false,
                );
            }
            Err(error) => self.set_status(error.to_string(), true),
        }
    }

    fn open_agent_preview(&mut self) {
        let Some(agent) = self.focused_agent().cloned() else {
            return;
        };
        let mut lines = Vec::new();
        lines.push(format!("source:  {} ({})", agent.path.display(), agent.origin_tag()));
        lines.push(format!("desc:    {}", agent.description));
        lines.push(String::new());
        if let Some(error) = &agent.parse_error {
            lines.push(format!("ERROR: {error}"));
        } else {
            let choice = DefinitionChoice::new(&agent.name);
            match self.options.harness.resolve_agent(&choice, &[]) {
                Ok(resolved) => {
                    lines.push(format!(
                        "roles:   {}",
                        if agent.roles.is_empty() {
                            "(none)".to_owned()
                        } else {
                            agent.roles.join(", ")
                        }
                    ));
                    lines.push(format!(
                        "tools:   {}",
                        resolved
                            .tools
                            .as_deref()
                            .map(|tools| {
                                if tools.is_empty() {
                                    "(none)".to_owned()
                                } else {
                                    tools.join(", ")
                                }
                            })
                            .unwrap_or_else(|| "(all)".to_owned())
                    ));
                    let mut all_skills: Vec<String> = resolved
                        .skill_dirs
                        .iter()
                        .filter_map(|dir| dir.file_name().map(|name| name.to_string_lossy().into_owned()))
                        .collect();
                    for (name, provider) in &resolved.provided_skills {
                        all_skills.push(format!("{name} ({})", provider.as_str()));
                    }
                    lines.push(format!(
                        "skills:  {}",
                        if all_skills.is_empty() {
                            "(none)".to_owned()
                        } else {
                            all_skills.join(", ")
                        }
                    ));
                    let mcp_names: Vec<&str> =
                        resolved.mcp_servers.keys().map(String::as_str).collect();
                    lines.push(format!(
                        "mcp:     {}",
                        if mcp_names.is_empty() {
                            "(none)".to_owned()
                        } else {
                            mcp_names.join(", ")
                        }
                    ));
                    lines.push(String::new());
                    lines.push("── resolved prompt ─────────────────────────────────────────".to_owned());
                    lines.extend(resolved.text.lines().map(str::to_owned));
                }
                Err(error) => {
                    lines.push(format!("resolve error: {error}"));
                }
            }
        }
        self.mode = Mode::Overlay {
            title: format!("Preview · {}  (↑/↓ scroll · Esc close)", agent.name),
            lines,
            scroll: 0,
        };
    }

    fn run_check_overlay(&mut self) {
        self.reload(None);
        match &self.snapshot.check_summary {
            Ok(summary) => self.set_status(format!("✓ {summary}"), false),
            Err(problems) => {
                self.mode = Mode::Overlay {
                    title: format!("Check errors ({}) · Esc close", problems.len()),
                    lines: problems.clone(),
                    scroll: 0,
                };
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Option<ExternalAction> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return None;
        }

        match &mut self.mode {
            Mode::Overlay { scroll, lines, .. } => {
                let max_scroll = lines.len().saturating_sub(1);
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('v') => {
                        self.mode = Mode::Normal;
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        *scroll = (*scroll + 1).min(max_scroll);
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        *scroll = scroll.saturating_sub(1);
                    }
                    KeyCode::PageDown => {
                        *scroll = (*scroll + 15).min(max_scroll);
                    }
                    KeyCode::PageUp => {
                        *scroll = scroll.saturating_sub(15);
                    }
                    KeyCode::Home | KeyCode::Char('g') => *scroll = 0,
                    KeyCode::End | KeyCode::Char('G') => *scroll = max_scroll,
                    _ => {}
                }
                return None;
            }
            Mode::Filter => {
                match key.code {
                    KeyCode::Esc => {
                        self.filter.clear();
                        self.mode = Mode::Normal;
                        self.rebuild_rows(None);
                    }
                    KeyCode::Enter => {
                        self.mode = Mode::Normal;
                    }
                    KeyCode::Up => self.move_row(-1),
                    KeyCode::Down => self.move_row(1),
                    KeyCode::Left => self.move_agent(-1),
                    KeyCode::Right => self.move_agent(1),
                    KeyCode::Backspace => {
                        self.filter.pop();
                        self.rebuild_rows(None);
                    }
                    KeyCode::Char(character) => {
                        self.filter.push(character);
                        self.rebuild_rows(None);
                    }
                    _ => {}
                }
                return None;
            }
            Mode::NewName(buffer) => {
                match key.code {
                    KeyCode::Esc => {
                        self.mode = Mode::Normal;
                    }
                    KeyCode::Backspace => {
                        buffer.pop();
                    }
                    KeyCode::Enter => {
                        let name = buffer.trim().to_owned();
                        if !is_bare_name(&name) {
                            self.set_status(
                                format!("invalid agent name {name:?} (use letters, digits, -, _)"),
                                true,
                            );
                            return None;
                        }
                        if let Some(base) = self.focused_agent().map(|agent| agent.name.clone()) {
                            self.mode = Mode::NewClone { name, base };
                        } else {
                            self.mode = Mode::Normal;
                            self.finish_create_agent(&name, None);
                        }
                    }
                    KeyCode::Char(character)
                        if character.is_ascii_alphanumeric()
                            || character == '-'
                            || character == '_' =>
                    {
                        buffer.push(character);
                    }
                    _ => {}
                }
                return None;
            }
            Mode::NewClone { name, base } => {
                let name = name.clone();
                let base = base.clone();
                match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => {
                        self.mode = Mode::Normal;
                        self.finish_create_agent(&name, Some(&base));
                    }
                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Enter => {
                        self.mode = Mode::Normal;
                        self.finish_create_agent(&name, None);
                    }
                    KeyCode::Esc => {
                        self.mode = Mode::Normal;
                    }
                    _ => {}
                }
                return None;
            }
            Mode::ConfirmReset(name) => {
                let name = name.clone();
                match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => {
                        self.mode = Mode::Normal;
                        match edit::reset_agent(
                            &self.options.harness,
                            &self.options.writable_root,
                            &name,
                        ) {
                            Ok(()) => {
                                self.reload(Some(&name));
                                self.set_status(format!("reset {name} to default"), false);
                            }
                            Err(error) => self.set_status(error.to_string(), true),
                        }
                    }
                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                        self.mode = Mode::Normal;
                    }
                    _ => {}
                }
                return None;
            }
            Mode::ConfirmDelete(name) => {
                let name = name.clone();
                match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => {
                        self.mode = Mode::Normal;
                        match edit::delete_agent(&self.options.writable_root, &name) {
                            Ok(()) => {
                                self.reload(None);
                                self.set_status(format!("deleted {name}"), false);
                            }
                            Err(error) => self.set_status(error.to_string(), true),
                        }
                    }
                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                        self.mode = Mode::Normal;
                    }
                    _ => {}
                }
                return None;
            }
            Mode::Normal => {}
        }

        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Esc => {
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.rebuild_rows(None);
                    self.set_status("cleared filter", false);
                } else {
                    self.should_quit = true;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_row(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_row(1),
            KeyCode::Left | KeyCode::Char('h') => self.move_agent(-1),
            KeyCode::Right | KeyCode::Char('l') => self.move_agent(1),
            KeyCode::Tab => self.move_section(1),
            KeyCode::BackTab => self.move_section(-1),
            KeyCode::PageUp => self.move_row(-10),
            KeyCode::PageDown => self.move_row(10),
            KeyCode::Home | KeyCode::Char('g') => {
                if let Some(first) = self.first_item_row() {
                    self.selected_row = first;
                }
            }
            KeyCode::End | KeyCode::Char('G') => {
                if let Some(last) = self.last_item_row() {
                    self.selected_row = last;
                }
            }
            KeyCode::Char(' ') | KeyCode::Enter => self.toggle_focused_cell(),
            KeyCode::Char('/') => {
                self.mode = Mode::Filter;
            }
            KeyCode::Char('a') => {
                let keep = self
                    .focused_item()
                    .map(|item| (item.section, item.name.clone()));
                self.show_all_skills = !self.show_all_skills;
                self.rebuild_rows(keep.as_ref().map(|(section, name)| (*section, name.as_str())));
                let label = if self.show_all_skills {
                    "showing all skills"
                } else {
                    "showing active & local skills"
                };
                self.set_status(label, false);
            }
            KeyCode::Char('v') => self.open_agent_preview(),
            KeyCode::Char('c') => self.run_check_overlay(),
            KeyCode::Char('n') => {
                self.mode = Mode::NewName(String::new());
            }
            KeyCode::Char('r') => {
                if let Some(agent) = self.focused_agent() {
                    if agent.in_writable && agent.has_lower {
                        self.mode = Mode::ConfirmReset(agent.name.clone());
                    } else if agent.in_writable {
                        self.set_status(
                            format!("{} is a custom agent (press d to delete)", agent.name),
                            false,
                        );
                    } else {
                        self.set_status(format!("{} is already at its default", agent.name), false);
                    }
                }
            }
            KeyCode::Char('d') => {
                if let Some(agent) = self.focused_agent() {
                    if agent.in_writable && !agent.has_lower {
                        self.mode = Mode::ConfirmDelete(agent.name.clone());
                    } else if agent.in_writable {
                        self.set_status(
                            format!("{} overrides a default (press r to reset)", agent.name),
                            false,
                        );
                    } else {
                        self.set_status(
                            format!("{} is a shipped default (cannot delete)", agent.name),
                            false,
                        );
                    }
                }
            }
            KeyCode::Char('e') => {
                if let Some(agent) = self.focused_agent() {
                    return Some(ExternalAction::EditAgent {
                        name: agent.name.clone(),
                        source_path: agent.path.clone(),
                    });
                }
            }
            _ => {}
        }
        None
    }

    fn finish_create_agent(&mut self, name: &str, from: Option<&str>) {
        match edit::create_agent(
            &self.options.harness,
            &self.options.writable_root,
            name,
            from,
            false,
        ) {
            Ok(path) => {
                self.reload(Some(name));
                self.set_status(
                    format!(
                        "created {} → {} (press e to edit prompt)",
                        name,
                        compact_path(&path)
                    ),
                    false,
                );
            }
            Err(error) => self.set_status(error.to_string(), true),
        }
    }

    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        if let Mode::Overlay {
            title,
            lines,
            scroll,
        } = &self.mode
        {
            let content: Vec<Line> = lines
                .iter()
                .skip(*scroll)
                .map(|line| Line::from(line.as_str()))
                .collect();
            let block = Block::default()
                .borders(Borders::ALL)
                .title(format!(" {title} "))
                .border_style(Style::default().fg(Color::Cyan));
            let paragraph = Paragraph::new(content)
                .block(block)
                .wrap(Wrap { trim: false });
            frame.render_widget(paragraph, area);
            return;
        }

        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(5),
            Constraint::Length(2),
            Constraint::Length(1),
        ])
        .split(area);

        self.draw_header(frame, chunks[0]);
        self.draw_matrix(frame, chunks[1]);
        self.draw_info(frame, chunks[2]);
        self.draw_footer(frame, chunks[3]);
    }

    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        let mut spans = vec![
            Span::styled(
                " tx-harness ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
        ];

        if self.mode == Mode::Filter || !self.filter.is_empty() {
            spans.push(Span::styled(
                "filter: ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::raw(&self.filter));
            if self.mode == Mode::Filter {
                spans.push(Span::styled("█", Style::default().fg(Color::Yellow)));
            }
            spans.push(Span::styled(
                "  (Esc clear)",
                Style::default().fg(Color::DarkGray),
            ));
        } else {
            spans.push(Span::styled(
                format!(
                    "{} agents · {} roles · {} skills · {} mcp",
                    self.snapshot.agents.len(),
                    self.snapshot.roles.len(),
                    self.snapshot.skills.len(),
                    self.snapshot.mcp_servers.len(),
                ),
                Style::default().fg(Color::DarkGray),
            ));
            spans.push(Span::raw("   "));
            match &self.snapshot.check_summary {
                Ok(_) => spans.push(Span::styled("✓ ok", Style::default().fg(Color::Green))),
                Err(problems) => spans.push(Span::styled(
                    format!("✗ {} error(s) (press c)", problems.len()),
                    Style::default().fg(Color::Red),
                )),
            }
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn draw_matrix(&mut self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_style(Style::default().fg(Color::DarkGray));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.height < 3 || inner.width < 24 {
            return;
        }

        let label_width = self
            .rows
            .iter()
            .filter_map(|row| match row {
                MatrixRow::Item(item) => Some(item.name.len() + 4),
                MatrixRow::Section { .. } => None,
            })
            .max()
            .unwrap_or(MIN_LABEL_WIDTH)
            .clamp(MIN_LABEL_WIDTH, MAX_LABEL_WIDTH)
            .min((inner.width as usize).saturating_sub(AGENT_COL_WIDTH + 2).max(12));

        let remaining_width = (inner.width as usize).saturating_sub(label_width + 2);
        let visible_cols = (remaining_width / AGENT_COL_WIDTH).max(1);
        let agent_count = self.snapshot.agents.len();

        if agent_count == 0 {
            let empty = Paragraph::new(Line::from(Span::styled(
                "  No agents found. Press n to create your first agent.",
                Style::default().fg(Color::DarkGray),
            )));
            frame.render_widget(empty, inner);
            return;
        }

        if self.selected_agent < self.col_scroll {
            self.col_scroll = self.selected_agent;
        } else if self.selected_agent >= self.col_scroll + visible_cols {
            self.col_scroll = self.selected_agent + 1 - visible_cols;
        }
        let col_end = (self.col_scroll + visible_cols).min(agent_count);

        // Header line (agent names) + divider + scrollable body.
        let mut header_spans = Vec::new();
        let left_arrow = if self.col_scroll > 0 { "◀ " } else { "  " };
        header_spans.push(Span::styled(
            format!("{left_arrow:<width$}", width = label_width),
            Style::default().fg(Color::DarkGray),
        ));
        for index in self.col_scroll..col_end {
            let agent = &self.snapshot.agents[index];
            let marker = if agent.parse_error.is_some() {
                "!"
            } else if agent.in_writable {
                "*"
            } else {
                ""
            };
            let title = truncate(&format!("{}{marker}", agent.name), AGENT_COL_WIDTH - 1);
            let centered = format!("{title:^width$}", width = AGENT_COL_WIDTH);
            let style = if index == self.selected_agent {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else if agent.parse_error.is_some() {
                Style::default().fg(Color::Red)
            } else {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            };
            header_spans.push(Span::styled(centered, style));
        }
        if col_end < agent_count {
            header_spans.push(Span::styled("▶", Style::default().fg(Color::DarkGray)));
        }

        let divider = Line::from(Span::styled(
            "─".repeat(inner.width as usize),
            Style::default().fg(Color::DarkGray),
        ));

        let body_height = (inner.height as usize).saturating_sub(2);
        if self.rows.is_empty() {
            let lines = vec![
                Line::from(header_spans),
                divider,
                Line::from(Span::styled(
                    "  No rows match filter.",
                    Style::default().fg(Color::DarkGray),
                )),
            ];
            frame.render_widget(Paragraph::new(lines), inner);
            return;
        }

        // Keep selected row (and its section header when moving up) in view.
        if self.selected_row < self.row_scroll {
            self.row_scroll = self.selected_row;
            if self.row_scroll > 0
                && matches!(self.rows[self.row_scroll - 1], MatrixRow::Section { .. })
            {
                self.row_scroll -= 1;
            }
        } else if self.selected_row >= self.row_scroll + body_height {
            self.row_scroll = self.selected_row + 1 - body_height;
        }

        let mut lines = Vec::with_capacity(body_height + 2);
        lines.push(Line::from(header_spans));
        lines.push(divider);

        let row_end = (self.row_scroll + body_height).min(self.rows.len());
        for row_index in self.row_scroll..row_end {
            match &self.rows[row_index] {
                MatrixRow::Section { kind, note } => {
                    let mut spans = vec![Span::styled(
                        format!("  {}", kind.title()),
                        Style::default()
                            .fg(Color::Blue)
                            .add_modifier(Modifier::BOLD),
                    )];
                    if let Some(note) = note {
                        spans.push(Span::styled(
                            format!("  ({note})"),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                    lines.push(Line::from(spans));
                }
                MatrixRow::Item(item) => {
                    let is_selected_row = row_index == self.selected_row;
                    let label_text = truncate(&item.name, label_width.saturating_sub(4));
                    let prefix = if is_selected_row { "  ▸ " } else { "    " };
                    let label_style = if is_selected_row {
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD)
                    } else if item.provided_by.is_some() {
                        Style::default().fg(Color::DarkGray)
                    } else {
                        Style::default().fg(Color::Gray)
                    };
                    let mut spans = vec![Span::styled(
                        format!(
                            "{prefix}{label_text:<width$}",
                            width = label_width.saturating_sub(4)
                        ),
                        label_style,
                    )];

                    for col_index in self.col_scroll..col_end {
                        let agent = &self.snapshot.agents[col_index];
                        let state = self.cell_state(agent, item);
                        let is_focused = is_selected_row && col_index == self.selected_agent;
                        let symbol = match state {
                            CellState::Direct => "●",
                            CellState::Inherited => "○",
                            CellState::Off => "·",
                        };
                        if is_focused {
                            let pad_left = (AGENT_COL_WIDTH.saturating_sub(3)) / 2;
                            let pad_right = AGENT_COL_WIDTH.saturating_sub(3 + pad_left);
                            spans.push(Span::raw(" ".repeat(pad_left)));
                            spans.push(Span::styled(
                                format!(" {symbol} "),
                                Style::default()
                                    .fg(Color::Black)
                                    .bg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD),
                            ));
                            spans.push(Span::raw(" ".repeat(pad_right)));
                        } else {
                            let cell_style = match state {
                                CellState::Direct => Style::default().fg(Color::Green),
                                CellState::Inherited => Style::default().fg(Color::Cyan),
                                CellState::Off => Style::default().fg(Color::DarkGray),
                            };
                            spans.push(Span::styled(
                                format!("{symbol:^width$}", width = AGENT_COL_WIDTH),
                                cell_style,
                            ));
                        }
                    }
                    lines.push(Line::from(spans));
                }
            }
        }

        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_info(&self, frame: &mut Frame, area: Rect) {
        let mut lines = Vec::with_capacity(2);

        // Line 1: focused row description (or inline prompt for new/confirm modes).
        match &self.mode {
            Mode::NewName(buffer) => {
                lines.push(Line::from(vec![
                    Span::styled(
                        "  new agent name: ",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(buffer.as_str()),
                    Span::styled("█", Style::default().fg(Color::Yellow)),
                    Span::styled(
                        "   (Enter next · Esc cancel)",
                        Style::default().fg(Color::DarkGray),
                    ),
                ]));
            }
            Mode::NewClone { name, base } => {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  create \"{name}\" — clone from \"{base}\"? "),
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("[y] clone   [n] blank starter   [Esc] cancel"),
                ]));
            }
            Mode::ConfirmReset(name) => {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  reset \"{name}\" to shipped default? "),
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("[y] reset   [n] cancel"),
                ]));
            }
            Mode::ConfirmDelete(name) => {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  delete custom agent \"{name}\"? "),
                        Style::default()
                            .fg(Color::Red)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("[y] delete   [n] cancel"),
                ]));
            }
            _ => {
                if let Some(item) = self.focused_item() {
                    let mut extra = String::new();
                    if item.section == SectionKind::Skills
                        && let Some(agent) = self.focused_agent()
                        && let Some(role) = agent.inherited_skills.get(&item.name)
                    {
                        extra = format!(" [from {role}]");
                    } else if item.section == SectionKind::Mcp
                        && let Some(tools) = self.snapshot.mcp_tools.get(&item.name)
                    {
                        extra = format!(" ({} tools)", tools.len());
                    }
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("  {} · {}", item.section.title(), item.name),
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(extra, Style::default().fg(Color::Cyan)),
                        Span::styled(
                            format!(" — {}", item.description),
                            Style::default().fg(Color::Gray),
                        ),
                    ]));
                } else {
                    lines.push(Line::from(""));
                }
            }
        }

        // Line 2: status toast OR focused agent summary.
        if let Some(status) = &self.status {
            let color = if status.is_error {
                Color::Red
            } else {
                Color::Green
            };
            lines.push(Line::from(Span::styled(
                format!("  {}", status.text),
                Style::default().fg(color),
            )));
        } else if let Some(agent) = self.focused_agent() {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {} ", agent.name),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("({}) ", agent.origin_tag()),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    format!("— {}", agent.description),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
        } else {
            lines.push(Line::from(""));
        }

        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        let hints = [
            ("↑↓←→", "move"),
            ("Space", "toggle"),
            ("Tab", "section"),
            ("e", "edit"),
            ("v", "view"),
            ("n", "new"),
            ("/", "filter"),
            ("a", "all"),
            ("q", "quit"),
        ];
        let mut spans = vec![Span::raw(" ")];
        for (index, (key, label)) in hints.iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled(
                *key,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(
                format!(" {label}"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }
}

enum ExternalAction {
    EditAgent { name: String, source_path: PathBuf },
}

/// Runs the interactive capability matrix until the user quits (`q` / `Esc` / `Ctrl-C`).
pub fn run(options: UiOptions) -> Result<(), HarnessError> {
    let mut app = App::new(options)?;
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, &mut app);
    ratatui::restore();
    result.map_err(|error| HarnessError::new(Path::new(""), None, error.to_string()))
}

fn event_loop(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> io::Result<()> {
    while !app.should_quit {
        app.poll_tools_discovery();
        terminal.draw(|frame| app.draw(frame))?;

        if !event::poll(POLL_INTERVAL)? {
            continue;
        }
        if let Event::Key(key) = event::read()?
            && let Some(action) = app.handle_key(key)
        {
            ratatui::restore();
            run_external_action(app, action);
            *terminal = ratatui::init();
        }
    }
    Ok(())
}

fn run_external_action(app: &mut App, action: ExternalAction) {
    match action {
        ExternalAction::EditAgent { name, source_path } => {
            let outcome = edit_agent_in_editor(&name, &source_path, &app.options.writable_root);
            match outcome {
                Ok(EditOutcome::Unchanged) => {
                    app.set_status(format!("{name}: no changes"), false);
                }
                Ok(EditOutcome::Saved(path)) => {
                    app.reload(Some(&name));
                    app.set_status(
                        format!("saved {name} → {}", compact_path(&path)),
                        false,
                    );
                }
                Err(error) => {
                    app.set_status(format!("edit failed: {error}"), true);
                }
            }
        }
    }
}

enum EditOutcome {
    Unchanged,
    Saved(PathBuf),
}

fn edit_agent_in_editor(
    name: &str,
    source_path: &Path,
    writable_root: &Path,
) -> Result<EditOutcome, HarnessError> {
    let original = fs::read_to_string(source_path)
        .map_err(|error| HarnessError::new(source_path, None, error.to_string()))?;

    let staging_dir = std::env::temp_dir().join(format!(
        "tx-harness-edit-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&staging_dir)
        .map_err(|error| HarnessError::new(&staging_dir, None, error.to_string()))?;
    let draft = staging_dir.join(format!("{name}.md"));
    fs::write(&draft, &original)
        .map_err(|error| HarnessError::new(&draft, None, error.to_string()))?;

    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "nvim".to_owned());

    let result = loop {
        let status = Command::new("sh")
            .arg("-c")
            .arg(format!("{editor} \"$1\""))
            .arg("tx-harness-editor")
            .arg(&draft)
            .status()
            .map_err(|error| HarnessError::new(&draft, None, format!("editor {editor:?}: {error}")));
        if let Err(error) = status {
            break Err(error);
        }
        let edited = match fs::read_to_string(&draft) {
            Ok(text) => text,
            Err(error) => break Err(HarnessError::new(&draft, None, error.to_string())),
        };
        if edited == original {
            break Ok(EditOutcome::Unchanged);
        }
        match read_agent(&draft) {
            Ok(_) => {
                let destination = edit::agent_path(writable_root, name);
                if let Some(parent) = destination.parent()
                    && let Err(error) = fs::create_dir_all(parent)
                {
                    break Err(HarnessError::new(parent, None, error.to_string()));
                }
                if let Err(error) = fs::write(&destination, &edited) {
                    break Err(HarnessError::new(&destination, None, error.to_string()));
                }
                break Ok(EditOutcome::Saved(destination));
            }
            Err(error) => {
                eprintln!("\ntx-harness: {error}");
                eprint!("[e]dit again / [d]iscard? ");
                let _ = io::Write::flush(&mut io::stderr());
                let mut answer = String::new();
                if io::stdin().read_line(&mut answer).is_err()
                    || !answer.trim().eq_ignore_ascii_case("e")
                {
                    break Err(error);
                }
            }
        }
    };

    let _ = fs::remove_dir_all(&staging_dir);
    result
}

fn load_snapshot(
    harness: &Harness,
    writable_root: &Path,
    previous_discovery: Option<&ToolsDiscovery>,
) -> Result<Snapshot, HarnessError> {
    let origins = harness.agent_origins()?;
    let mut role_skills_cache: BTreeMap<String, Vec<String>> = BTreeMap::new();

    let mut roles = Vec::new();
    for name in harness.role_files()?.keys() {
        let summary = match harness.role(name) {
            Ok(role) => {
                role_skills_cache.insert(name.clone(), role.skills.clone());
                role.summary_line()
            }
            Err(_) => "(invalid)".to_owned(),
        };
        roles.push((name.clone(), summary));
    }

    let mut discovered_tools: BTreeMap<String, String> = DEFAULT_TOOLS
        .iter()
        .map(|(name, description)| ((*name).to_owned(), (*description).to_owned()))
        .collect();
    if let Some(previous) = previous_discovery {
        for (name, description) in &previous.builtin_tools {
            discovered_tools.insert(name.clone(), description.clone());
        }
    }

    let mut agents = Vec::new();
    for (name, paths) in origins {
        let winning = paths.last().cloned().unwrap_or_default();
        let expected_writable = edit::agent_path(writable_root, &name);
        let in_writable = winning == expected_writable;
        let has_lower = paths.iter().any(|path| path != &expected_writable);
        match read_agent(&winning) {
            Ok(definition) => {
                for tool in &definition.tools {
                    discovered_tools
                        .entry(tool.clone())
                        .or_insert_with(|| "Tool referenced by agent definition".to_owned());
                }
                let mut inherited_skills = BTreeMap::new();
                for role_name in &definition.roles {
                    if let Some(granted) = role_skills_cache.get(role_name) {
                        for skill in granted {
                            inherited_skills
                                .entry(skill.clone())
                                .or_insert_with(|| role_name.clone());
                        }
                    }
                }
                agents.push(AgentColumn {
                    name,
                    description: definition.description,
                    path: winning,
                    in_writable,
                    has_lower,
                    roles: definition.roles,
                    tools: definition.tools,
                    mcp_servers: definition.mcp_servers,
                    skills: definition.skills,
                    inherited_skills,
                    parse_error: None,
                });
            }
            Err(error) => {
                agents.push(AgentColumn {
                    name,
                    description: "(invalid — press e to fix)".to_owned(),
                    path: winning,
                    in_writable,
                    has_lower,
                    roles: Vec::new(),
                    tools: Vec::new(),
                    mcp_servers: Vec::new(),
                    skills: Vec::new(),
                    inherited_skills: BTreeMap::new(),
                    parse_error: Some(error.message),
                });
            }
        }
    }

    let mut mcp_servers = Vec::new();
    for (name, (server, _)) in harness.mcp_servers()? {
        let description = match server {
            McpServer::Http { url, .. } => format!("http {url}"),
            McpServer::Stdio { command, args, .. } => {
                if args.is_empty() {
                    format!("stdio {command}")
                } else {
                    format!("stdio {command} {}", args.join(" "))
                }
            }
        };
        mcp_servers.push((name, description));
    }

    let mut skills = Vec::new();
    for (name, directory) in harness.skill_directories()? {
        match read_skill(&directory) {
            Ok(skill) => skills.push((name, skill.description, skill.provided_by)),
            Err(_) => skills.push((name, "(invalid)".to_owned(), None)),
        }
    }

    let check_summary = match harness.check(&[]) {
        Ok(report) if report.problems.is_empty() => Ok(format!(
            "ok: {} agents, {} roles, {} skills, {} MCP servers",
            report.agents, report.roles, report.skills, report.servers
        )),
        Ok(report) => Err(report
            .problems
            .into_iter()
            .map(|problem| problem.to_string())
            .collect()),
        Err(error) => Err(vec![error.to_string()]),
    };

    Ok(Snapshot {
        agents,
        roles,
        mcp_servers,
        skills,
        discovered_tools,
        mcp_tools: previous_discovery
            .map(|discovery| discovery.mcp_tools.clone())
            .unwrap_or_default(),
        check_summary,
    })
}

fn spawn_tools_discovery(command: String) -> Receiver<ToolsDiscovery> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let Ok(output) = Command::new("sh").arg("-c").arg(&command).output() else {
            return;
        };
        if !output.status.success() {
            return;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let parsed = parse_tools_listing(&stdout);
        let _ = sender.send(parsed);
    });
    receiver
}

/// Parses `tx harness ls tools` output into built-in tools and per-MCP-server tool lists.
fn parse_tools_listing(output: &str) -> ToolsDiscovery {
    let mut discovery = ToolsDiscovery::default();
    let mut current_mcp: Option<String> = None;
    for raw in output.lines() {
        let line = raw.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(heading) = line.strip_suffix(':') {
            if let Some(server) = heading.strip_prefix("mcp ") {
                current_mcp = Some(server.trim().to_owned());
            } else {
                current_mcp = None;
            }
            continue;
        }
        if let Some((name, description)) = line.split_once('\t') {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            if let Some(server) = &current_mcp {
                discovery
                    .mcp_tools
                    .entry(server.clone())
                    .or_default()
                    .push(name.to_owned());
            } else {
                let note = description.trim();
                let note = if note.is_empty() {
                    "Engine built-in tool"
                } else {
                    note
                };
                discovery
                    .builtin_tools
                    .entry(name.to_owned())
                    .or_insert_with(|| note.to_owned());
            }
        }
    }
    discovery
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars <= 1 {
        return "…".to_owned();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn compact_path(path: &Path) -> String {
    if let Ok(home) = std::env::var("HOME")
        && let Ok(stripped) = path.strip_prefix(&home)
    {
        return format!("~/{}", stripped.display());
    }
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_file(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn parses_tx_harness_ls_tools_output() {
        let sample = "\
claude:
Bash\tShell execution
Read\tRead files
# note

mcp linear:
list_issues\tList Linear issues
create_issue\tCreate an issue
";
        let parsed = parse_tools_listing(sample);
        assert_eq!(
            parsed.builtin_tools.get("Bash").map(String::as_str),
            Some("Shell execution")
        );
        assert_eq!(
            parsed.mcp_tools.get("linear"),
            Some(&vec!["list_issues".to_owned(), "create_issue".to_owned()])
        );
    }

    #[test]
    fn app_toggles_tool_and_role_and_tracks_inherited_skills() {
        let shipped = TempDir::new().unwrap();
        let user = TempDir::new().unwrap();
        write_file(
            &shipped.path().join("roles/COMMON.md"),
            "---\nskills: [tx-artifacts]\n---\nCommon rules.\n",
        );
        write_file(
            &shipped.path().join("skills/tx-artifacts/SKILL.md"),
            "---\nname: tx-artifacts\ndescription: Artifacts skill\n---\nBody.\n",
        );
        write_file(
            &shipped.path().join("agents/developer.md"),
            "---\nname: developer\ndescription: Dev\ntools: [Bash, Read]\nroles: [COMMON]\n---\nPrompt.\n",
        );

        let harness = Harness::new([shipped.path().to_path_buf(), user.path().to_path_buf()]);
        let mut app = App::new(UiOptions {
            harness,
            writable_root: user.path().to_path_buf(),
            tools_command: None,
        })
        .unwrap();

        assert_eq!(app.snapshot.agents.len(), 1);
        assert_eq!(
            app.snapshot.agents[0].inherited_skills.get("tx-artifacts"),
            Some(&"COMMON".to_owned())
        );

        // Select Bash tool row and toggle it off -> copy-on-write into user root.
        let bash_index = app
            .rows
            .iter()
            .position(|row| matches!(row, MatrixRow::Item(item) if item.section == SectionKind::Tools && item.name == "Bash"))
            .unwrap();
        app.selected_row = bash_index;
        app.toggle_focused_cell();

        assert!(user.path().join("agents/developer.md").is_file());
        assert!(!app.snapshot.agents[0].tools.contains(&"Bash".to_owned()));
        assert_eq!(app.snapshot.agents[0].origin_tag(), "override");
    }
}
