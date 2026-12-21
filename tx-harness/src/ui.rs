//! Standalone interactive single-agent workspace (`tx-harness ui`).
//!
//! Renders agents in a left file-tree sidebar and focuses the right panel on one agent at a time
//! (roles, skills, MCP servers, and built-in tools with inline descriptions), paired with a live
//! Neovim preview pane (`--nvim`) or built-in Markdown side preview. Every toggle writes directly
//! to plain `agents/<name>.md` files (copy-on-write into `writable_root`), and `e` edits the
//! currently focused agent or capability in `$EDITOR`.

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
use crate::ui_preview::{NvimBridge, render_markdown};
use crate::{
    DefinitionChoice, Harness, HarnessError, MCP_FILE, McpServer, ROLES_DIR, ROLE_SUFFIX,
    SKILLS_DIR, SKILL_FILE, SkillProvider, is_bare_name, read_agent, read_agent_fragment,
    read_mcp, read_role, read_skill,
};

const POLL_INTERVAL: Duration = Duration::from_millis(120);
const CLAUDE_ENGINE: &str = "claude";
const BUILTIN_TOOLS_TOGGLE_LABEL: &str = "all claude";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusPane {
    Agents,
    Capabilities,
}

/// Tree-ready entry for the left Agents sidebar (supports grouping later).
enum AgentTreeEntry {
    #[allow(dead_code)]
    Group { label: String },
    Agent { index: usize },
}

/// Default Claude built-in tool catalog shown immediately on startup before any optional
/// `--tools-cmd` finishes. When live discovery reports Claude's tools, these descriptions are
/// preserved instead of being overwritten with generic `"built-in"` labels.
const DEFAULT_CLAUDE_TOOLS: &[(&str, &str)] = &[
    ("Agent", "Spawn subagents"),
    ("AskUserQuestion", "Ask the operator structured questions"),
    ("Bash", "Run shell commands"),
    ("CronCreate", "Create a scheduled cron trigger"),
    ("CronDelete", "Delete a scheduled cron trigger"),
    ("CronList", "List scheduled cron triggers"),
    ("Edit", "Edit existing files"),
    ("EnterPlanMode", "Enter interactive plan mode"),
    ("EnterWorktree", "Create and switch to a git worktree"),
    ("ExitPlanMode", "Exit interactive plan mode"),
    ("ExitWorktree", "Leave a git worktree"),
    ("ListAgents", "List running agents"),
    ("Monitor", "Watch background command output"),
    ("NotebookEdit", "Edit Jupyter notebooks"),
    ("Read", "Read files"),
    ("ReportFindings", "Submit structured review findings"),
    ("ScheduleWakeup", "Schedule a delayed wakeup"),
    ("SendMessage", "Send a message to another agent"),
    ("Skill", "Invoke a skill"),
    ("TaskStop", "Stop a running background task"),
    ("ToolSearch", "Load deferred tool schemas"),
    ("WebFetch", "Fetch web pages"),
    ("WebSearch", "Search the web"),
    ("Workflow", "Run a workflow script"),
    ("Write", "Create or overwrite files"),
];

/// Descriptions for legacy or extra Claude tool names that may still appear in existing agent files.
const EXTRA_CLAUDE_TOOL_DESCRIPTIONS: &[(&str, &str)] = &[
    ("Glob", "Find files by glob pattern"),
    ("Grep", "Search file contents"),
    ("TodoWrite", "Maintain a task checklist"),
];

fn known_claude_tool_description(name: &str) -> Option<&'static str> {
    DEFAULT_CLAUDE_TOOLS
        .iter()
        .chain(EXTRA_CLAUDE_TOOL_DESCRIPTIONS.iter())
        .find(|(tool, _)| *tool == name)
        .map(|(_, description)| *description)
}

fn prefixed_tool_label(engine: &str, name: &str) -> String {
    format!("{engine}:{name}")
}

/// Configuration for [`run`].
#[derive(Clone, Debug)]
pub struct UiOptions {
    pub harness: Harness,
    pub writable_root: PathBuf,
    /// Optional shell command (e.g. `tx harness ls tools`) run in the background to enrich the
    /// built-in tool list and MCP server tool listings without blocking startup.
    pub tools_command: Option<String>,
    /// Connect to an existing `nvim --listen <sock>` server for live side-panel previews.
    pub nvim_server: Option<PathBuf>,
    /// When true and `$TMUX` is set (and `nvim_server` is `None`), automatically open a right-hand
    /// `nvim` preview pane in the current tmux window and close it on exit.
    pub nvim_pane: bool,
    /// Additional arguments passed to the spawned companion `nvim` (e.g. `-c` runtimepath setup).
    pub nvim_args: Vec<String>,
}

#[derive(Clone, Debug)]
struct AgentColumn {
    name: String,
    description: String,
    path: PathBuf,
    fragment_paths: Vec<PathBuf>,
    local_paths: Vec<PathBuf>,
    in_writable: bool,
    has_lower: bool,
    roles: Vec<String>,
    tools: Vec<String>,
    mcp_servers: Vec<String>,
    skills: Vec<String>,
    /// Role name -> agent fragment label that grants it.
    inherited_roles: BTreeMap<String, String>,
    /// Tool name -> agent fragment label that grants it.
    inherited_tools: BTreeMap<String, String>,
    /// MCP server name -> agent fragment label that grants it.
    inherited_mcp_servers: BTreeMap<String, String>,
    /// Skill name -> role name or agent fragment label that grants it.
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

    fn has_extensions(&self) -> bool {
        !self.fragment_paths.is_empty() || !self.local_paths.is_empty()
    }

    fn has_role(&self, name: &str) -> bool {
        self.roles.iter().any(|role| role == name) || self.inherited_roles.contains_key(name)
    }

    fn has_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|tool| tool == name) || self.inherited_tools.contains_key(name)
    }

    fn has_mcp(&self, name: &str) -> bool {
        self.mcp_servers.iter().any(|server| server == name)
            || self.inherited_mcp_servers.contains_key(name)
    }

    fn inherited_source(&self, section: SectionKind, name: &str) -> Option<&str> {
        match section {
            SectionKind::Roles => self.inherited_roles.get(name).map(String::as_str),
            SectionKind::Tools => self.inherited_tools.get(name).map(String::as_str),
            SectionKind::Mcp => self.inherited_mcp_servers.get(name).map(String::as_str),
            SectionKind::Skills => self.inherited_skills.get(name).map(String::as_str),
        }
    }
}

fn fragment_label(path: &Path, is_local: bool) -> String {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    if is_local {
        return file_name;
    }
    match path
        .parent()
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy())
    {
        Some(directory) => format!("{directory}/{file_name}"),
        None => file_name,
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
            SectionKind::Skills => "Skills",
            SectionKind::Mcp => "MCP",
            SectionKind::Tools => "Built-in tools",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowKind {
    Role,
    BuiltinToolsToggle,
    Tool,
    Mcp,
    Skill,
}

#[derive(Clone, Debug)]
struct RowItem {
    section: SectionKind,
    kind: RowKind,
    /// Display label in the matrix (e.g. `built-in tools`, `claude:Bash`, `COMMON`).
    label: String,
    /// Underlying identifier written to frontmatter or looked up in the harness (`Bash`, `COMMON`).
    name: String,
    description: String,
    provided_by: Option<SkillProvider>,
    engine: Option<String>,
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
    Partial,
    Inherited,
    Off,
}

#[derive(Clone, Debug, Default)]
struct ToolsDiscovery {
    /// Authoritative Claude built-in tools reported by `--tools-cmd` (when non-empty).
    claude_tools: BTreeMap<String, String>,
    mcp_tools: BTreeMap<String, Vec<(String, String)>>,
    mcp_notes: BTreeMap<String, String>,
}

struct BuiltinToolPartition<'a> {
    enabled: Vec<(&'a str, &'a str)>,
    disabled: Vec<(&'a str, &'a str)>,
}

#[derive(Clone, Debug)]
struct Snapshot {
    agents: Vec<AgentColumn>,
    roles: Vec<(String, String)>,
    mcp_servers: Vec<(String, String)>,
    skills: Vec<(String, String, Option<SkillProvider>)>,
    /// Live or default Claude built-in tools, merged with any tools referenced by agent files.
    discovered_tools: BTreeMap<String, String>,
    /// Preserved live discovery result across reloads.
    live_claude_tools: BTreeMap<String, String>,
    mcp_tools: BTreeMap<String, Vec<(String, String)>>,
    mcp_notes: BTreeMap<String, String>,
    check_summary: Result<String, Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewTarget {
    Row,
    Agent,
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
        preview: Option<PreviewTarget>,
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
    focus: FocusPane,
    selected_row: usize,
    selected_agent: usize,
    row_scroll: usize,
    agent_scroll: usize,
    filter: String,
    show_builtin_tools: bool,
    show_all_skills: bool,
    mode: Mode,
    status: Option<StatusMessage>,
    tools_rx: Option<Receiver<ToolsDiscovery>>,
    preview_target: PreviewTarget,
    side_preview: bool,
    side_scroll: usize,
    last_terminal_width: u16,
    nvim: Option<NvimBridge>,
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
            focus: FocusPane::Agents,
            selected_row: 0,
            selected_agent: 0,
            row_scroll: 0,
            agent_scroll: 0,
            filter: String::new(),
            show_builtin_tools: false,
            show_all_skills: false,
            mode: Mode::Normal,
            status: None,
            tools_rx,
            preview_target: PreviewTarget::Agent,
            side_preview: true,
            side_scroll: 0,
            last_terminal_width: 0,
            nvim: None,
            should_quit: false,
        };
        app.rebuild_rows(None);
        app.start_nvim_bridge();
        Ok(app)
    }

    fn start_nvim_bridge(&mut self) {
        if self.options.nvim_server.is_none() && !self.options.nvim_pane {
            return;
        }
        let initial_path = self.resolve_direct_preview_path(self.preview_target);
        match NvimBridge::start(
            self.options.nvim_server.clone(),
            self.options.nvim_pane,
            &self.options.nvim_args,
            initial_path.as_deref(),
        ) {
            Ok(Some(bridge)) => {
                self.nvim = Some(bridge);
                self.sync_nvim_preview(true);
            }
            Ok(None) => {}
            Err(error) => {
                self.set_status(format!("nvim preview unavailable: {error}"), true);
            }
        }
    }

    /// Direct on-disk file path when the focused target already has a clean markdown file (used
    /// for initial `nvim` startup before `preview_dir` exists).
    fn resolve_direct_preview_path(&self, target: PreviewTarget) -> Option<PathBuf> {
        match target {
            PreviewTarget::Agent => self
                .focused_agent()
                .filter(|agent| !agent.has_extensions())
                .map(|agent| agent.path.clone()),
            PreviewTarget::Row => {
                let item = self.focused_item()?;
                match item.section {
                    SectionKind::Skills => self
                        .options
                        .harness
                        .skill_directories()
                        .ok()?
                        .get(&item.name)
                        .map(|dir| dir.join(SKILL_FILE)),
                    SectionKind::Roles => {
                        let role = self.options.harness.role(&item.name).ok()?;
                        if role.fragment_paths.is_empty() && role.local_paths.is_empty() {
                            Some(role.path)
                        } else {
                            None
                        }
                    }
                    SectionKind::Mcp | SectionKind::Tools => None,
                }
            }
        }
    }

    /// Updates the companion Neovim preview buffer (if connected) to match the current cursor and
    /// `preview_target`.
    fn sync_nvim_preview(&mut self, force: bool) {
        if self.nvim.is_none() {
            return;
        }
        let target = self.preview_target;
        let path = match target {
            PreviewTarget::Agent => {
                let Some(agent) = self.focused_agent() else {
                    return;
                };
                if !agent.has_extensions() {
                    Some(agent.path.clone())
                } else {
                    let (_, markdown) = self.build_agent_markdown();
                    self.nvim.as_ref().and_then(|bridge| {
                        bridge.write_preview_file(&format!("agent-{}.md", agent.name), &markdown)
                    })
                }
            }
            PreviewTarget::Row => {
                let Some(item) = self.focused_item().cloned() else {
                    return;
                };
                match item.section {
                    SectionKind::Skills => self
                        .options
                        .harness
                        .skill_directories()
                        .ok()
                        .and_then(|dirs| dirs.get(&item.name).map(|dir| dir.join(SKILL_FILE))),
                    SectionKind::Roles => match self.options.harness.role(&item.name) {
                        Ok(role) if role.fragment_paths.is_empty() && role.local_paths.is_empty() => {
                            Some(role.path)
                        }
                        _ => {
                            let (_, markdown) = self.build_row_markdown();
                            self.nvim.as_ref().and_then(|bridge| {
                                bridge.write_preview_file(&format!("role-{}.md", item.name), &markdown)
                            })
                        }
                    },
                    SectionKind::Mcp => {
                        let (_, markdown) = self.build_row_markdown();
                        self.nvim.as_ref().and_then(|bridge| {
                            bridge.write_preview_file(&format!("mcp-{}.md", item.name), &markdown)
                        })
                    }
                    SectionKind::Tools => {
                        let filename = match item.kind {
                            RowKind::BuiltinToolsToggle => "builtin-tools.md".to_owned(),
                            _ => format!("tool-{}.md", item.label.replace(':', "-")),
                        };
                        let (_, markdown) = self.build_row_markdown();
                        self.nvim.as_ref().and_then(|bridge| {
                            bridge.write_preview_file(&filename, &markdown)
                        })
                    }
                }
            }
        };
        if let (Some(bridge), Some(path)) = (self.nvim.as_mut(), path) {
            bridge.show_file(&path, force);
        }
    }

    /// Builds `(title, markdown_text)` for the currently focused row (Skill / Role / MCP / Tool).
    fn build_row_markdown(&self) -> (String, String) {
        let Some(item) = self.focused_item() else {
            return self.build_agent_markdown();
        };
        let mut out = String::new();
        match item.section {
            SectionKind::Roles => match self.options.harness.role(&item.name) {
                Ok(role) => {
                    out.push_str(&format!("# Role: {}\n\n", item.name));
                    out.push_str(&format!("- **Source:** `{}`\n", role.path.display()));
                    if !role.fragment_paths.is_empty() {
                        let fragments: Vec<String> = role
                            .fragment_paths
                            .iter()
                            .map(|path| format!("`{}`", compact_path(path)))
                            .collect();
                        out.push_str(&format!("- **Drop-in fragments:** {}\n", fragments.join(", ")));
                    }
                    if !role.local_paths.is_empty() {
                        let locals: Vec<String> = role
                            .local_paths
                            .iter()
                            .map(|path| format!("`{}`", compact_path(path)))
                            .collect();
                        out.push_str(&format!("- **Local extensions:** {}\n", locals.join(", ")));
                    }
                    out.push_str(&format!(
                        "- **Granted skills:** {}\n",
                        if role.skills.is_empty() {
                            "(none)".to_owned()
                        } else {
                            role.skills.join(", ")
                        }
                    ));
                    let used_by: Vec<&str> = self
                        .snapshot
                        .agents
                        .iter()
                        .filter(|agent| agent.has_role(&item.name))
                        .map(|agent| agent.name.as_str())
                        .collect();
                    out.push_str(&format!(
                        "- **Used by:** {}\n\n---\n\n",
                        if used_by.is_empty() {
                            "(none)".to_owned()
                        } else {
                            used_by.join(", ")
                        }
                    ));
                    out.push_str(&role.body);
                }
                Err(error) => out.push_str(&format!("# Role: {}\n\nError: {error}\n", item.name)),
            },
            SectionKind::Skills => match self.options.harness.skill(&item.name) {
                Ok(skill) => {
                    let skill_file = skill.directory.join(SKILL_FILE);
                    match fs::read_to_string(&skill_file) {
                        Ok(raw) => out.push_str(&raw),
                        Err(error) => {
                            out.push_str(&format!("# Skill: {}\n\nRead error: {error}\n", item.name))
                        }
                    }
                }
                Err(error) => out.push_str(&format!("# Skill: {}\n\nError: {error}\n", item.name)),
            },
            SectionKind::Mcp => match self.options.harness.mcp_servers() {
                Ok(servers) => match servers.get(&item.name) {
                    Some((server, path)) => {
                        out.push_str(&format!("# MCP Server: {}\n\n", item.name));
                        out.push_str(&format!("- **Source:** `{}`\n", path.display()));
                        match server {
                            McpServer::Http { url, headers } => {
                                out.push_str("- **Transport:** `http`\n");
                                out.push_str(&format!("- **URL:** `{url}`\n"));
                                if !headers.is_empty() {
                                    let keys: Vec<&str> =
                                        headers.keys().map(String::as_str).collect();
                                    out.push_str(&format!("- **Headers:** {}\n", keys.join(", ")));
                                }
                            }
                            McpServer::Stdio { command, args, env } => {
                                out.push_str("- **Transport:** `stdio`\n");
                                out.push_str(&format!("- **Command:** `{command}`\n"));
                                if !args.is_empty() {
                                    out.push_str(&format!("- **Args:** `{}`\n", args.join(" ")));
                                }
                                if !env.is_empty() {
                                    let keys: Vec<&str> = env.keys().map(String::as_str).collect();
                                    out.push_str(&format!("- **Env:** {}\n", keys.join(", ")));
                                }
                            }
                        }
                        let used_by: Vec<&str> = self
                            .snapshot
                            .agents
                            .iter()
                            .filter(|agent| agent.has_mcp(&item.name))
                            .map(|agent| agent.name.as_str())
                            .collect();
                        out.push_str(&format!(
                            "- **Used by:** {}\n\n## Tools\n\n",
                            if used_by.is_empty() {
                                "(none)".to_owned()
                            } else {
                                used_by.join(", ")
                            }
                        ));
                        match self.snapshot.mcp_tools.get(&item.name) {
                            Some(tools) if !tools.is_empty() => {
                                for (tool, description) in tools {
                                    if description.is_empty() {
                                        out.push_str(&format!("- `{tool}`\n"));
                                    } else {
                                        out.push_str(&format!("- `{tool}` — {description}\n"));
                                    }
                                }
                            }
                            _ if self.tools_rx.is_some() => {
                                out.push_str("Discovering MCP tools in background…\n");
                            }
                            _ => {
                                if let Some(note) = self.snapshot.mcp_notes.get(&item.name) {
                                    out.push_str(&format!("({note})\n"));
                                } else {
                                    out.push_str("(no live tool listing available)\n");
                                }
                            }
                        }
                        out.push_str("\n## mcp.json\n\n```json\n");
                        if let Ok(raw) = fs::read_to_string(path) {
                            out.push_str(&raw);
                            if !raw.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                        out.push_str("```\n");
                    }
                    None => out.push_str(&format!("# MCP Server: {}\n\nNot found.\n", item.name)),
                },
                Err(error) => out.push_str(&format!("# MCP Server: {}\n\nError: {error}\n", item.name)),
            },
            SectionKind::Tools => match item.kind {
                RowKind::BuiltinToolsToggle => {
                    out.push_str("# Built-in Tools (claude)\n\n");
                    out.push_str(
                        "Claude built-in tools are hidden behind this toggle by default. Press `Space` to enable or disable all Claude tools on the focused agent, or `Enter` / `t` to expand individual `claude:*` rows.\n\n",
                    );
                    if let Some(agent) = self.focused_agent() {
                        let partition = self.partition_builtin_tools(agent);
                        out.push_str(&format!(
                            "- **Focused agent:** `{}` ({}/{} enabled)\n\n",
                            agent.name,
                            partition.enabled.len(),
                            self.snapshot.discovered_tools.len()
                        ));
                        out.push_str("## Enabled\n\n");
                        if partition.enabled.is_empty() {
                            out.push_str("(none)\n");
                        } else {
                            for (name, description) in partition.enabled {
                                out.push_str(&format!(
                                    "- `{}` — {description}\n",
                                    prefixed_tool_label(CLAUDE_ENGINE, name)
                                ));
                            }
                        }
                        out.push_str("\n## Disabled\n\n");
                        if partition.disabled.is_empty() {
                            out.push_str("(none)\n");
                        } else {
                            for (name, description) in partition.disabled {
                                out.push_str(&format!(
                                    "- `{}` — {description}\n",
                                    prefixed_tool_label(CLAUDE_ENGINE, name)
                                ));
                            }
                        }
                    }
                }
                _ => {
                    out.push_str(&format!("# Built-in Tool: {}\n\n", item.label));
                    out.push_str(&format!("{}\n\n", item.description));
                    let used_by: Vec<&str> = self
                        .snapshot
                        .agents
                        .iter()
                        .filter(|agent| agent.has_tool(&item.name))
                        .map(|agent| agent.name.as_str())
                        .collect();
                    let engine_label = item.engine.as_deref().unwrap_or(CLAUDE_ENGINE);
                    out.push_str(&format!(
                        "- **Engine:** `{engine_label}` (frontmatter name: `{}`)\n- **Enabled on:** {}\n",
                        item.name,
                        if used_by.is_empty() {
                            "(none)".to_owned()
                        } else {
                            used_by.join(", ")
                        }
                    ));
                }
            },
        }
        (format!("{}: {}", item.section.title(), item.label), out)
    }

    /// Builds `(title, markdown_text)` for the currently focused agent.
    fn build_agent_markdown(&self) -> (String, String) {
        let Some(agent) = self.focused_agent() else {
            return ("Agent".to_owned(), "No agent selected.\n".to_owned());
        };
        let mut out = String::new();
        if let Some(error) = &agent.parse_error {
            out.push_str(&format!("# Agent: {}\n\nError: {error}\n", agent.name));
        } else if agent.has_extensions() {
            match self.options.harness.agent(&agent.name) {
                Ok(merged) => {
                    out.push_str(&format!("# Agent: {}\n\n", merged.name));
                    out.push_str(&format!("- **Source:** `{}`\n", merged.path.display()));
                    if !merged.fragment_paths.is_empty() {
                        let fragments: Vec<String> = merged
                            .fragment_paths
                            .iter()
                            .map(|path| format!("`{}`", compact_path(path)))
                            .collect();
                        out.push_str(&format!("- **Drop-in fragments:** {}\n", fragments.join(", ")));
                    }
                    if !merged.local_paths.is_empty() {
                        let locals: Vec<String> = merged
                            .local_paths
                            .iter()
                            .map(|path| format!("`{}`", compact_path(path)))
                            .collect();
                        out.push_str(&format!("- **Local extensions:** {}\n", locals.join(", ")));
                    }
                    out.push_str(&format!(
                        "- **Roles:** {}\n",
                        if merged.roles.is_empty() {
                            "(none)".to_owned()
                        } else {
                            merged.roles.join(", ")
                        }
                    ));
                    out.push_str(&format!(
                        "- **Skills:** {}\n",
                        if merged.skills.is_empty() {
                            "(none)".to_owned()
                        } else {
                            merged.skills.join(", ")
                        }
                    ));
                    out.push_str(&format!(
                        "- **Tools:** {}\n",
                        if merged.tools.is_empty() {
                            "(none)".to_owned()
                        } else {
                            merged.tools.join(", ")
                        }
                    ));
                    if !merged.mcp_servers.is_empty() {
                        out.push_str(&format!("- **MCP:** {}\n", merged.mcp_servers.join(", ")));
                    }
                    out.push_str("\n---\n\n");
                    out.push_str(&merged.prompt);
                    if !merged.prompt.ends_with('\n') {
                        out.push('\n');
                    }
                }
                Err(error) => {
                    out.push_str(&format!("# Agent: {}\n\nError: {error}\n", agent.name));
                }
            }
        } else {
            match fs::read_to_string(&agent.path) {
                Ok(raw) => out.push_str(&raw),
                Err(error) => {
                    out.push_str(&format!("# Agent: {}\n\nRead error: {error}\n", agent.name))
                }
            }
        }
        (format!("Agent: {} ({})", agent.name, agent.origin_tag()), out)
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
            claude_tools: self.snapshot.live_claude_tools.clone(),
            mcp_tools: self.snapshot.mcp_tools.clone(),
            mcp_notes: self.snapshot.mcp_notes.clone(),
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
                self.side_scroll = 0;
                self.sync_nvim_preview(true);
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
            if !discovery.claude_tools.is_empty() {
                self.snapshot.live_claude_tools = discovery.claude_tools.clone();
                let mut merged = discovery.claude_tools;
                for agent in &self.snapshot.agents {
                    for tool in agent
                        .tools
                        .iter()
                        .chain(agent.inherited_tools.keys())
                    {
                        merged.entry(tool.clone()).or_insert_with(|| {
                            known_claude_tool_description(tool)
                                .unwrap_or("Tool referenced by agent definition")
                                .to_owned()
                        });
                    }
                }
                self.snapshot.discovered_tools = merged;
            }
            self.snapshot.mcp_tools = discovery.mcp_tools;
            self.snapshot.mcp_notes = discovery.mcp_notes;
            self.rebuild_rows(
                previous_item
                    .as_ref()
                    .map(|(section, name)| (*section, name.as_str())),
            );
            self.sync_nvim_preview(true);
        }
    }

    fn partition_builtin_tools<'a>(&'a self, agent: &AgentColumn) -> BuiltinToolPartition<'a> {
        let mut enabled = Vec::new();
        let mut disabled = Vec::new();
        for (name, description) in &self.snapshot.discovered_tools {
            if agent.has_tool(name) {
                enabled.push((name.as_str(), description.as_str()));
            } else {
                disabled.push((name.as_str(), description.as_str()));
            }
        }
        BuiltinToolPartition { enabled, disabled }
    }

    fn rebuild_rows(&mut self, keep_selection: Option<(SectionKind, &str)>) {
        let filter_lower = self.filter.trim().to_ascii_lowercase();
        let filtering = !filter_lower.is_empty();
        let matches_filter = |label: &str, name: &str, description: &str| -> bool {
            if !filtering {
                return true;
            }
            label.to_ascii_lowercase().contains(&filter_lower)
                || name.to_ascii_lowercase().contains(&filter_lower)
                || description.to_ascii_lowercase().contains(&filter_lower)
        };

        let mut rows = Vec::new();

        // Roles
        let roles: Vec<RowItem> = self
            .snapshot
            .roles
            .iter()
            .filter(|(name, description)| matches_filter(name, name, description))
            .map(|(name, description)| RowItem {
                section: SectionKind::Roles,
                kind: RowKind::Role,
                label: name.clone(),
                name: name.clone(),
                description: description.clone(),
                provided_by: None,
                engine: None,
            })
            .collect();
        if !roles.is_empty() {
            rows.push(MatrixRow::Section {
                kind: SectionKind::Roles,
                note: None,
            });
            rows.extend(roles.into_iter().map(MatrixRow::Item));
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
                    && matches_filter(name, name, description)
            })
            .map(|(name, description, provided_by)| RowItem {
                section: SectionKind::Skills,
                kind: RowKind::Skill,
                label: name.clone(),
                name: name.clone(),
                description: description.clone(),
                provided_by: *provided_by,
                engine: None,
            })
            .collect();
        if !skills.is_empty() {
            let note = if filtering || (!self.show_all_skills && skills.len() < total_skills) {
                Some(format!("{}/{total_skills}", skills.len()))
            } else {
                Some(format!("{total_skills}"))
            };
            rows.push(MatrixRow::Section {
                kind: SectionKind::Skills,
                note,
            });
            rows.extend(skills.into_iter().map(MatrixRow::Item));
        }

        // MCP servers
        let mcps: Vec<RowItem> = self
            .snapshot
            .mcp_servers
            .iter()
            .filter(|(name, description)| matches_filter(name, name, description))
            .map(|(name, description)| RowItem {
                section: SectionKind::Mcp,
                kind: RowKind::Mcp,
                label: name.clone(),
                name: name.clone(),
                description: description.clone(),
                provided_by: None,
                engine: None,
            })
            .collect();
        if !mcps.is_empty() {
            rows.push(MatrixRow::Section {
                kind: SectionKind::Mcp,
                note: None,
            });
            rows.extend(mcps.into_iter().map(MatrixRow::Item));
        }

        // Built-in tools: at the bottom, collapsed by default; `t` toggles the hidden `claude:*`
        // rows on/off (and active `/` filtering auto-reveals matching tools).
        let total_tools = self.snapshot.discovered_tools.len();
        let matching_tools: Vec<RowItem> = self
            .snapshot
            .discovered_tools
            .iter()
            .filter_map(|(name, description)| {
                let label = prefixed_tool_label(CLAUDE_ENGINE, name);
                matches_filter(&label, name, description).then(|| RowItem {
                    section: SectionKind::Tools,
                    kind: RowKind::Tool,
                    label,
                    name: name.clone(),
                    description: description.clone(),
                    provided_by: None,
                    engine: Some(CLAUDE_ENGINE.to_owned()),
                })
            })
            .collect();
        let show_toggle_row = !filtering
            || matches_filter(
                BUILTIN_TOOLS_TOGGLE_LABEL,
                "built-in tools",
                "claude built-in tools",
            );
        let show_individual_tools = self.show_builtin_tools || filtering;
        if show_toggle_row || !matching_tools.is_empty() {
            let note = if filtering {
                Some(format!("{}/{total_tools}", matching_tools.len()))
            } else if self.show_builtin_tools {
                Some(format!("{total_tools}"))
            } else {
                Some(format!("{total_tools} hidden"))
            };
            rows.push(MatrixRow::Section {
                kind: SectionKind::Tools,
                note,
            });
            if show_toggle_row {
                rows.push(MatrixRow::Item(RowItem {
                    section: SectionKind::Tools,
                    kind: RowKind::BuiltinToolsToggle,
                    label: BUILTIN_TOOLS_TOGGLE_LABEL.to_owned(),
                    name: BUILTIN_TOOLS_TOGGLE_LABEL.to_owned(),
                    description: format!("{total_tools} claude built-in tools"),
                    provided_by: None,
                    engine: Some(CLAUDE_ENGINE.to_owned()),
                }));
            }
            if show_individual_tools {
                rows.extend(matching_tools.into_iter().map(MatrixRow::Item));
            }
        }

        self.rows = rows;

        if let Some((target_section, target_name)) = keep_selection {
            if let Some(index) = self.rows.iter().position(|row| match row {
                MatrixRow::Item(item) => item.section == target_section && item.name == target_name,
                MatrixRow::Section { .. } => false,
            }) {
                self.selected_row = index;
                return;
            }
            if target_section == SectionKind::Tools
                && let Some(index) = self.rows.iter().position(|row| {
                    matches!(
                        row,
                        MatrixRow::Item(item) if item.kind == RowKind::BuiltinToolsToggle
                    )
                })
            {
                self.selected_row = index;
                return;
            }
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
        match item.kind {
            RowKind::Role => {
                if agent.roles.iter().any(|name| name == &item.name) {
                    CellState::Direct
                } else if agent.inherited_roles.contains_key(&item.name) {
                    CellState::Inherited
                } else {
                    CellState::Off
                }
            }
            RowKind::BuiltinToolsToggle => {
                let total = self.snapshot.discovered_tools.len();
                if total == 0 {
                    return CellState::Off;
                }
                let enabled_count = self
                    .snapshot
                    .discovered_tools
                    .keys()
                    .filter(|tool| agent.has_tool(tool))
                    .count();
                if enabled_count == 0 {
                    CellState::Off
                } else if enabled_count == total {
                    CellState::Direct
                } else {
                    CellState::Partial
                }
            }
            RowKind::Tool => {
                if agent.tools.iter().any(|name| name == &item.name) {
                    CellState::Direct
                } else if agent.inherited_tools.contains_key(&item.name) {
                    CellState::Inherited
                } else {
                    CellState::Off
                }
            }
            RowKind::Mcp => {
                if agent.mcp_servers.iter().any(|name| name == &item.name) {
                    CellState::Direct
                } else if agent.inherited_mcp_servers.contains_key(&item.name) {
                    CellState::Inherited
                } else {
                    CellState::Off
                }
            }
            RowKind::Skill => {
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
        self.status = None;
    }

    fn move_section(&mut self, delta: isize) {
        let section_starts = self.section_start_indices();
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
        self.status = None;
    }

    fn section_start_indices(&self) -> Vec<usize> {
        self.rows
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
            .collect()
    }

    fn focus_agents_pane(&mut self) {
        self.focus = FocusPane::Agents;
        self.preview_target = PreviewTarget::Agent;
        self.side_scroll = 0;
        self.status = None;
        self.sync_nvim_preview(true);
    }

    fn focus_capabilities_pane(&mut self) {
        self.focus = FocusPane::Capabilities;
        self.preview_target = PreviewTarget::Row;
        self.side_scroll = 0;
        self.status = None;
        self.sync_nvim_preview(true);
    }

    fn agent_tree_entries(&self) -> Vec<AgentTreeEntry> {
        (0..self.snapshot.agents.len())
            .map(|index| AgentTreeEntry::Agent { index })
            .collect()
    }

    fn move_agent(&mut self, delta: isize) {
        if self.snapshot.agents.is_empty() {
            return;
        }
        let last = self.snapshot.agents.len().saturating_sub(1) as isize;
        let next = (self.selected_agent as isize + delta).clamp(0, last) as usize;
        self.selected_agent = next;
        self.status = None;
    }

    fn toggle_builtin_tools_visibility(&mut self) {
        let keep = self
            .focused_item()
            .map(|item| (item.section, item.name.clone()));
        self.show_builtin_tools = !self.show_builtin_tools;
        self.rebuild_rows(
            keep.as_ref()
                .map(|(section, name)| (*section, name.as_str())),
        );
        let label = if self.show_builtin_tools {
            "built-in tools: expanded"
        } else {
            "built-in tools: hidden"
        };
        self.set_status(label, false);
        self.side_scroll = 0;
        self.sync_nvim_preview(true);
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

        if item.kind == RowKind::BuiltinToolsToggle {
            let all_claude_tools: Vec<String> = self
                .snapshot
                .discovered_tools
                .keys()
                .cloned()
                .collect();
            let all_enabled = !all_claude_tools.is_empty()
                && all_claude_tools
                    .iter()
                    .all(|tool| agent.tools.iter().any(|existing| existing == tool));
            let values: Vec<String> = if all_enabled {
                agent
                    .tools
                    .iter()
                    .filter(|tool| !self.snapshot.discovered_tools.contains_key(*tool))
                    .cloned()
                    .collect()
            } else {
                let mut combined = agent.tools.clone();
                for tool in &all_claude_tools {
                    if !combined.iter().any(|existing| existing == tool) {
                        combined.push(tool.clone());
                    }
                }
                combined
            };
            match edit::set_agent_list(
                &self.options.harness,
                &self.options.writable_root,
                &agent.name,
                AgentListField::Tools,
                &values,
            ) {
                Ok(written) => {
                    let action = if all_enabled { "disabled" } else { "enabled" };
                    self.reload(Some(&agent.name));
                    self.set_status(
                        format!(
                            "{action} all claude built-in tools on {} → {}",
                            agent.name,
                            compact_path(&written)
                        ),
                        false,
                    );
                }
                Err(error) => self.set_status(error.to_string(), true),
            }
            return;
        }

        let is_direct = match item.section {
            SectionKind::Roles => agent.roles.iter().any(|name| name == &item.name),
            SectionKind::Tools => agent.tools.iter().any(|name| name == &item.name),
            SectionKind::Mcp => agent.mcp_servers.iter().any(|name| name == &item.name),
            SectionKind::Skills => agent.skills.iter().any(|name| name == &item.name),
        };
        if !is_direct
            && let Some(source) = agent.inherited_source(item.section, &item.name)
        {
            let hint = if item.section == SectionKind::Skills && !source.ends_with(".md") {
                format!(
                    "{} is inherited from role {source} — toggle {source} above to change it",
                    item.name
                )
            } else {
                format!(
                    "{} is added by drop-in extension {source} — edit that fragment to change it",
                    item.label
                )
            };
            self.set_status(hint, false);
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
                        item.label,
                        agent.name,
                        compact_path(&written)
                    ),
                    false,
                );
            }
            Err(error) => self.set_status(error.to_string(), true),
        }
    }

    fn open_preview(&mut self, target: PreviewTarget) {
        match target {
            PreviewTarget::Row => self.open_row_preview(),
            PreviewTarget::Agent => self.open_agent_preview(),
        }
    }

    fn open_row_preview(&mut self) {
        let Some(item) = self.focused_item().cloned() else {
            self.open_agent_preview();
            return;
        };
        let mut lines = Vec::new();
        match item.section {
            SectionKind::Roles => match self.options.harness.role(&item.name) {
                Ok(role) => {
                    lines.push(format!("source:     {}", role.path.display()));
                    if !role.fragment_paths.is_empty() {
                        let fragments: Vec<String> = role
                            .fragment_paths
                            .iter()
                            .map(|path| compact_path(path))
                            .collect();
                        lines.push(format!("fragments:  {}", fragments.join(", ")));
                    }
                    if !role.local_paths.is_empty() {
                        let locals: Vec<String> = role
                            .local_paths
                            .iter()
                            .map(|path| compact_path(path))
                            .collect();
                        lines.push(format!("local:      {}", locals.join(", ")));
                    }
                    lines.push(format!(
                        "skills:     {}",
                        if role.skills.is_empty() {
                            "(none)".to_owned()
                        } else {
                            role.skills.join(", ")
                        }
                    ));
                    let used_by: Vec<&str> = self
                        .snapshot
                        .agents
                        .iter()
                        .filter(|agent| agent.has_role(&item.name))
                        .map(|agent| agent.name.as_str())
                        .collect();
                    lines.push(format!(
                        "used by:    {}",
                        if used_by.is_empty() {
                            "(none)".to_owned()
                        } else {
                            used_by.join(", ")
                        }
                    ));
                    lines.push(String::new());
                    lines.push("── role content ────────────────────────────────────────────".to_owned());
                    lines.extend(role.body.lines().map(str::to_owned));
                }
                Err(error) => lines.push(format!("ERROR: {error}")),
            },
            SectionKind::Skills => match self.options.harness.skill(&item.name) {
                Ok(skill) => {
                    let skill_file = skill.directory.join(SKILL_FILE);
                    lines.push(format!("source:     {}", skill_file.display()));
                    lines.push(format!("desc:       {}", skill.description));
                    if let Some(provider) = skill.provided_by {
                        lines.push(format!("provider:   {} (engine reference stub)", provider.as_str()));
                    }
                    if let Ok(entries) = fs::read_dir(&skill.directory) {
                        let mut siblings: Vec<String> = entries
                            .flatten()
                            .filter_map(|entry| {
                                let file_name = entry.file_name().to_string_lossy().into_owned();
                                (file_name != SKILL_FILE).then_some(file_name)
                            })
                            .collect();
                        siblings.sort();
                        if !siblings.is_empty() {
                            lines.push(format!("files:      {}", siblings.join(", ")));
                        }
                    }
                    let used_by: Vec<String> = self
                        .snapshot
                        .agents
                        .iter()
                        .filter_map(|agent| {
                            if agent.skills.iter().any(|name| name == &item.name) {
                                Some(agent.name.clone())
                            } else {
                                agent
                                    .inherited_skills
                                    .get(&item.name)
                                    .map(|role| format!("{} (via {role})", agent.name))
                            }
                        })
                        .collect();
                    lines.push(format!(
                        "used by:    {}",
                        if used_by.is_empty() {
                            "(none)".to_owned()
                        } else {
                            used_by.join(", ")
                        }
                    ));
                    lines.push(String::new());
                    lines.push("── SKILL.md ────────────────────────────────────────────────".to_owned());
                    match fs::read_to_string(&skill_file) {
                        Ok(raw) => lines.extend(raw.lines().map(str::to_owned)),
                        Err(error) => lines.push(format!("read error: {error}")),
                    }
                }
                Err(error) => lines.push(format!("ERROR: {error}")),
            },
            SectionKind::Mcp => match self.options.harness.mcp_servers() {
                Ok(servers) => match servers.get(&item.name) {
                    Some((server, path)) => {
                        lines.push(format!("source:     {}", path.display()));
                        match server {
                            McpServer::Http { url, headers } => {
                                lines.push("transport:  http".to_owned());
                                lines.push(format!("url:        {url}"));
                                if !headers.is_empty() {
                                    let keys: Vec<&str> =
                                        headers.keys().map(String::as_str).collect();
                                    lines.push(format!("headers:    {}", keys.join(", ")));
                                }
                            }
                            McpServer::Stdio { command, args, env } => {
                                lines.push("transport:  stdio".to_owned());
                                lines.push(format!("command:    {command}"));
                                if !args.is_empty() {
                                    lines.push(format!("args:       {}", args.join(" ")));
                                }
                                if !env.is_empty() {
                                    let keys: Vec<&str> = env.keys().map(String::as_str).collect();
                                    lines.push(format!("env:        {}", keys.join(", ")));
                                }
                            }
                        }
                        let used_by: Vec<&str> = self
                            .snapshot
                            .agents
                            .iter()
                            .filter(|agent| agent.has_mcp(&item.name))
                            .map(|agent| agent.name.as_str())
                            .collect();
                        lines.push(format!(
                            "used by:    {}",
                            if used_by.is_empty() {
                                "(none)".to_owned()
                            } else {
                                used_by.join(", ")
                            }
                        ));
                        lines.push(String::new());
                        lines.push("── server tools ────────────────────────────────────────────".to_owned());
                        match self.snapshot.mcp_tools.get(&item.name) {
                            Some(tools) if !tools.is_empty() => {
                                for (tool, description) in tools {
                                    if description.is_empty() {
                                        lines.push(format!("  {tool}"));
                                    } else {
                                        lines.push(format!("  {tool} — {description}"));
                                    }
                                }
                            }
                            _ if self.tools_rx.is_some() => {
                                lines.push("  (discovering MCP tools in background…)".to_owned());
                            }
                            _ => {
                                if let Some(note) = self.snapshot.mcp_notes.get(&item.name) {
                                    lines.push(format!("  ({note})"));
                                } else {
                                    lines.push("  (no live tool listing available)".to_owned());
                                }
                            }
                        }
                        lines.push(String::new());
                        lines.push("── mcp.json ────────────────────────────────────────────────".to_owned());
                        match fs::read_to_string(path) {
                            Ok(raw) => lines.extend(raw.lines().map(str::to_owned)),
                            Err(error) => lines.push(format!("read error: {error}")),
                        }
                    }
                    None => lines.push(format!("MCP server {:?} not found", item.name)),
                },
                Err(error) => lines.push(format!("ERROR: {error}")),
            },
            SectionKind::Tools => match item.kind {
                RowKind::BuiltinToolsToggle => {
                    lines.push("group:      claude built-in tools".to_owned());
                    lines.push(
                        "usage:      Space toggles all claude tools on the focused agent; Enter or t expands individual claude:* rows."
                            .to_owned(),
                    );
                    if let Some(agent) = self.focused_agent() {
                        let partition = self.partition_builtin_tools(agent);
                        lines.push(format!(
                            "agent:      {} ({}/{} enabled)",
                            agent.name,
                            partition.enabled.len(),
                            self.snapshot.discovered_tools.len()
                        ));
                        lines.push(String::new());
                        lines.push("── enabled tools ───────────────────────────────────────────".to_owned());
                        if partition.enabled.is_empty() {
                            lines.push("  (none)".to_owned());
                        } else {
                            for (name, description) in partition.enabled {
                                lines.push(format!(
                                    "  {} — {description}",
                                    prefixed_tool_label(CLAUDE_ENGINE, name)
                                ));
                            }
                        }
                        lines.push(String::new());
                        lines.push("── disabled tools ──────────────────────────────────────────".to_owned());
                        if partition.disabled.is_empty() {
                            lines.push("  (none)".to_owned());
                        } else {
                            for (name, description) in partition.disabled {
                                lines.push(format!(
                                    "  {} — {description}",
                                    prefixed_tool_label(CLAUDE_ENGINE, name)
                                ));
                            }
                        }
                    }
                }
                _ => {
                    let engine_label = item.engine.as_deref().unwrap_or(CLAUDE_ENGINE);
                    lines.push(format!("tool:       {}", item.label));
                    lines.push(format!(
                        "engine:     {engine_label} (frontmatter name: {})",
                        item.name
                    ));
                    lines.push(format!("desc:       {}", item.description));
                    let used_by: Vec<&str> = self
                        .snapshot
                        .agents
                        .iter()
                        .filter(|agent| agent.has_tool(&item.name))
                        .map(|agent| agent.name.as_str())
                        .collect();
                    lines.push(format!(
                        "enabled on: {}",
                        if used_by.is_empty() {
                            "(none)".to_owned()
                        } else {
                            used_by.join(", ")
                        }
                    ));
                    lines.push(String::new());
                    lines.push(
                        "Tip: press Esc and Space to toggle this tool on any agent, or Tab to preview the focused agent."
                            .to_owned(),
                    );
                }
            },
        }
        let agent_hint = self
            .focused_agent()
            .map(|agent| format!("Tab: {} · ", agent.name))
            .unwrap_or_default();
        let edit_hint = if item.section == SectionKind::Tools {
            ""
        } else {
            "e: edit · "
        };
        self.mode = Mode::Overlay {
            title: format!(
                "{}: {}  ({agent_hint}{edit_hint}↑↓ scroll · Esc close)",
                item.section.title(),
                item.label
            ),
            lines,
            scroll: 0,
            preview: Some(PreviewTarget::Row),
        };
    }

    fn open_agent_preview(&mut self) {
        let Some(agent) = self.focused_agent().cloned() else {
            return;
        };
        let mut lines = Vec::new();
        lines.push(format!("source:  {} ({})", agent.path.display(), agent.origin_tag()));
        if !agent.fragment_paths.is_empty() {
            let fragments: Vec<String> = agent
                .fragment_paths
                .iter()
                .map(|path| compact_path(path))
                .collect();
            lines.push(format!("fragments: {}", fragments.join(", ")));
        }
        if !agent.local_paths.is_empty() {
            let locals: Vec<String> = agent
                .local_paths
                .iter()
                .map(|path| compact_path(path))
                .collect();
            lines.push(format!("local:   {}", locals.join(", ")));
        }
        lines.push(format!("desc:    {}", agent.description));
        lines.push(String::new());
        if let Some(error) = &agent.parse_error {
            lines.push(format!("ERROR: {error}"));
        } else {
            let choice = DefinitionChoice::new(&agent.name);
            match self.options.harness.resolve_agent(&choice, &[]) {
                Ok(resolved) => {
                    let all_roles: Vec<&str> = agent
                        .roles
                        .iter()
                        .map(String::as_str)
                        .chain(agent.inherited_roles.keys().map(String::as_str))
                        .collect();
                    lines.push(format!(
                        "roles:   {}",
                        if all_roles.is_empty() {
                            "(none)".to_owned()
                        } else {
                            all_roles.join(", ")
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
        let row_hint = self
            .focused_item()
            .map(|item| format!("Tab: {} · ", item.label))
            .unwrap_or_default();
        self.mode = Mode::Overlay {
            title: format!("Agent: {}  ({row_hint}e: edit · ↑↓ scroll · Esc close)", agent.name),
            lines,
            scroll: 0,
            preview: Some(PreviewTarget::Agent),
        };
    }

    fn edit_action_for_focused_row(&mut self) -> Option<EditAction> {
        let item = self.focused_item()?.clone();
        match item.section {
            SectionKind::Roles => match self.options.harness.role_files() {
                Ok(files) => match files.get(&item.name) {
                    Some(path) => Some(EditAction::Role {
                        name: item.name,
                        source_path: path.clone(),
                    }),
                    None => {
                        self.set_status(format!("role {:?} file not found", item.name), true);
                        None
                    }
                },
                Err(error) => {
                    self.set_status(error.to_string(), true);
                    None
                }
            },
            SectionKind::Skills => match self.options.harness.skill_directories() {
                Ok(directories) => match directories.get(&item.name) {
                    Some(directory) => Some(EditAction::Skill {
                        name: item.name,
                        source_dir: directory.clone(),
                    }),
                    None => {
                        self.set_status(format!("skill {:?} directory not found", item.name), true);
                        None
                    }
                },
                Err(error) => {
                    self.set_status(error.to_string(), true);
                    None
                }
            },
            SectionKind::Mcp => {
                let writable_mcp = self.options.writable_root.join(MCP_FILE);
                let source_path = if writable_mcp.is_file() {
                    writable_mcp
                } else {
                    match self.options.harness.mcp_servers() {
                        Ok(servers) => match servers.get(&item.name) {
                            Some((_, path)) => path.clone(),
                            None => writable_mcp,
                        },
                        Err(error) => {
                            self.set_status(error.to_string(), true);
                            return None;
                        }
                    }
                };
                Some(EditAction::Mcp {
                    name: item.name,
                    source_path,
                })
            }
            SectionKind::Tools => {
                let agent_hint = self
                    .focused_agent()
                    .map(|agent| format!(" or e to edit {}", agent.name))
                    .unwrap_or_default();
                self.set_status(
                    format!(
                        "{} is a built-in engine tool — press Space to toggle{agent_hint}",
                        item.label
                    ),
                    false,
                );
                None
            }
        }
    }

    fn open_help_overlay(&mut self) {
        let lines = vec![
            "# Keybindings".to_owned(),
            String::new(),
            "## Navigation".to_owned(),
            "- `j` / `k` or `↑` / `↓` — move in focused pane".to_owned(),
            "- `h` / `l` or `←` / `→` — switch between Agents and Capabilities".to_owned(),
            "- `Tab` / `Shift-Tab` — jump to next / previous section".to_owned(),
            "- `g` / `G`, `PgUp` / `PgDn` — top / bottom / page".to_owned(),
            "- `/` — filter capabilities (`Esc` clear, `Enter` keep)".to_owned(),
            String::new(),
            "## Toggles & Authoring".to_owned(),
            "- `Space` — toggle focused capability (or all Claude tools on `all claude`)".to_owned(),
            "- `Enter` — open Capabilities from Agents, toggle hidden tools on `all claude`, or toggle item".to_owned(),
            "- `t` — toggle hidden built-in tools (`claude:*`)".to_owned(),
            "- `a` — toggle all skills (including engine-provided stubs)".to_owned(),
            "- `e` — edit focused agent (in Agents) or focused role/skill/MCP (in Capabilities)".to_owned(),
            "- `E` — edit the other target (agent from Capabilities, item from Agents)".to_owned(),
            "- `n` — create new agent (blank or clone)".to_owned(),
            "- `r` — reset overridden agent to shipped default".to_owned(),
            "- `d` — delete custom agent".to_owned(),
            String::new(),
            "## Preview & Checks".to_owned(),
            "- `v` — flip preview between focused agent and focused capability".to_owned(),
            "- `V` — toggle built-in side preview (when not using Neovim)".to_owned(),
            "- `[` / `]` or `Ctrl-u` / `Ctrl-d` — scroll built-in preview".to_owned(),
            "- `c` — run harness validation check".to_owned(),
            "- `?` — toggle this help".to_owned(),
            "- `q` / `Esc` — quit".to_owned(),
        ];
        self.mode = Mode::Overlay {
            title: "Help (? or Esc to close)".to_owned(),
            lines,
            scroll: 0,
            preview: None,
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
                    preview: None,
                };
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Option<EditAction> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return None;
        }

        match &mut self.mode {
            Mode::Overlay {
                scroll,
                lines,
                preview,
                ..
            } => {
                let max_scroll = lines.len().saturating_sub(1);
                let preview_kind = *preview;
                match key.code {
                    KeyCode::Esc
                    | KeyCode::Char('q')
                    | KeyCode::Char('?')
                    | KeyCode::Char('v')
                    | KeyCode::Char('V') => {
                        self.mode = Mode::Normal;
                    }
                    KeyCode::Tab | KeyCode::BackTab => {
                        if let Some(current) = preview_kind {
                            let next = match current {
                                PreviewTarget::Row => PreviewTarget::Agent,
                                PreviewTarget::Agent => PreviewTarget::Row,
                            };
                            self.open_preview(next);
                        }
                    }
                    KeyCode::Char('e') => {
                        if let Some(current) = preview_kind {
                            self.mode = Mode::Normal;
                            return match current {
                                PreviewTarget::Row => self.edit_action_for_focused_row(),
                                PreviewTarget::Agent => self.focused_agent().map(|agent| {
                                    EditAction::Agent {
                                        name: agent.name.clone(),
                                        source_path: agent.path.clone(),
                                    }
                                }),
                            };
                        }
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
                self.side_scroll = 0;
                self.sync_nvim_preview(false);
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
            KeyCode::Up | KeyCode::Char('k') => match self.focus {
                FocusPane::Agents => {
                    self.move_agent(-1);
                    self.preview_target = PreviewTarget::Agent;
                    self.side_scroll = 0;
                    self.sync_nvim_preview(true);
                }
                FocusPane::Capabilities => {
                    self.move_row(-1);
                    self.preview_target = PreviewTarget::Row;
                    self.side_scroll = 0;
                    self.sync_nvim_preview(false);
                }
            },
            KeyCode::Down | KeyCode::Char('j') => match self.focus {
                FocusPane::Agents => {
                    self.move_agent(1);
                    self.preview_target = PreviewTarget::Agent;
                    self.side_scroll = 0;
                    self.sync_nvim_preview(true);
                }
                FocusPane::Capabilities => {
                    self.move_row(1);
                    self.preview_target = PreviewTarget::Row;
                    self.side_scroll = 0;
                    self.sync_nvim_preview(false);
                }
            },
            KeyCode::Left | KeyCode::Char('h') => match self.focus {
                FocusPane::Agents => {}
                FocusPane::Capabilities => self.focus_agents_pane(),
            },
            KeyCode::Right | KeyCode::Char('l') => match self.focus {
                FocusPane::Agents => self.focus_capabilities_pane(),
                FocusPane::Capabilities => {}
            },
            KeyCode::Tab => match self.focus {
                FocusPane::Agents => self.focus_capabilities_pane(),
                FocusPane::Capabilities => {
                    self.move_section(1);
                    self.preview_target = PreviewTarget::Row;
                    self.side_scroll = 0;
                    self.sync_nvim_preview(false);
                }
            },
            KeyCode::BackTab => match self.focus {
                FocusPane::Agents => self.focus_capabilities_pane(),
                FocusPane::Capabilities => {
                    self.move_section(-1);
                    self.preview_target = PreviewTarget::Row;
                    self.side_scroll = 0;
                    self.sync_nvim_preview(false);
                }
            },
            KeyCode::PageUp => match self.focus {
                FocusPane::Agents => {
                    self.move_agent(-5);
                    self.preview_target = PreviewTarget::Agent;
                    self.side_scroll = 0;
                    self.sync_nvim_preview(true);
                }
                FocusPane::Capabilities => {
                    self.move_row(-10);
                    self.preview_target = PreviewTarget::Row;
                    self.side_scroll = 0;
                    self.sync_nvim_preview(false);
                }
            },
            KeyCode::PageDown => match self.focus {
                FocusPane::Agents => {
                    self.move_agent(5);
                    self.preview_target = PreviewTarget::Agent;
                    self.side_scroll = 0;
                    self.sync_nvim_preview(true);
                }
                FocusPane::Capabilities => {
                    self.move_row(10);
                    self.preview_target = PreviewTarget::Row;
                    self.side_scroll = 0;
                    self.sync_nvim_preview(false);
                }
            },
            KeyCode::Char('[') => {
                self.side_scroll = self.side_scroll.saturating_sub(5);
            }
            KeyCode::Char(']') => {
                self.side_scroll = self.side_scroll.saturating_add(5);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.side_scroll = self.side_scroll.saturating_sub(10);
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.side_scroll = self.side_scroll.saturating_add(10);
            }
            KeyCode::Home | KeyCode::Char('g') => match self.focus {
                FocusPane::Agents => {
                    self.selected_agent = 0;
                    self.status = None;
                    self.side_scroll = 0;
                    self.sync_nvim_preview(true);
                }
                FocusPane::Capabilities => {
                    if let Some(first) = self.first_item_row() {
                        self.selected_row = first;
                        self.status = None;
                        self.side_scroll = 0;
                        self.sync_nvim_preview(false);
                    }
                }
            },
            KeyCode::End | KeyCode::Char('G') => match self.focus {
                FocusPane::Agents => {
                    if !self.snapshot.agents.is_empty() {
                        self.selected_agent = self.snapshot.agents.len() - 1;
                        self.status = None;
                        self.side_scroll = 0;
                        self.sync_nvim_preview(true);
                    }
                }
                FocusPane::Capabilities => {
                    if let Some(last) = self.last_item_row() {
                        self.selected_row = last;
                        self.status = None;
                        self.side_scroll = 0;
                        self.sync_nvim_preview(false);
                    }
                }
            },
            KeyCode::Char(' ') => match self.focus {
                FocusPane::Agents => self.focus_capabilities_pane(),
                FocusPane::Capabilities => self.toggle_focused_cell(),
            },
            KeyCode::Enter => match self.focus {
                FocusPane::Agents => self.focus_capabilities_pane(),
                FocusPane::Capabilities => {
                    if self
                        .focused_item()
                        .is_some_and(|item| item.kind == RowKind::BuiltinToolsToggle)
                    {
                        self.toggle_builtin_tools_visibility();
                    } else {
                        self.toggle_focused_cell();
                    }
                }
            },
            KeyCode::Char('t') => self.toggle_builtin_tools_visibility(),
            KeyCode::Char('/') => {
                self.focus = FocusPane::Capabilities;
                self.status = None;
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
                self.sync_nvim_preview(false);
            }
            KeyCode::Char('v') => {
                let next = match self.preview_target {
                    PreviewTarget::Row => PreviewTarget::Agent,
                    PreviewTarget::Agent => PreviewTarget::Row,
                };
                if self.nvim.is_some() {
                    self.preview_target = next;
                    self.sync_nvim_preview(true);
                    let label = match next {
                        PreviewTarget::Row => "nvim preview: following focused row",
                        PreviewTarget::Agent => "nvim preview: following focused agent",
                    };
                    self.set_status(label, false);
                } else if self.last_terminal_width >= 100 {
                    if !self.side_preview {
                        self.side_preview = true;
                    } else {
                        self.preview_target = next;
                    }
                    self.side_scroll = 0;
                } else {
                    self.open_preview(self.preview_target);
                }
            }
            KeyCode::Char('V') => {
                if self.nvim.is_none() && self.last_terminal_width >= 100 {
                    self.side_preview = !self.side_preview;
                } else {
                    let next = match self.preview_target {
                        PreviewTarget::Row => PreviewTarget::Agent,
                        PreviewTarget::Agent => PreviewTarget::Row,
                    };
                    self.preview_target = next;
                    if self.nvim.is_some() {
                        self.sync_nvim_preview(true);
                    } else {
                        self.open_preview(next);
                    }
                }
            }
            KeyCode::Char('?') => self.open_help_overlay(),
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
            KeyCode::Char('e') => match self.focus {
                FocusPane::Agents => {
                    if let Some(agent) = self.focused_agent() {
                        return Some(EditAction::Agent {
                            name: agent.name.clone(),
                            source_path: agent.path.clone(),
                        });
                    }
                }
                FocusPane::Capabilities => {
                    return self.edit_action_for_focused_row();
                }
            },
            KeyCode::Char('E') => match self.focus {
                FocusPane::Agents => {
                    return self.edit_action_for_focused_row();
                }
                FocusPane::Capabilities => {
                    if let Some(agent) = self.focused_agent() {
                        return Some(EditAction::Agent {
                            name: agent.name.clone(),
                            source_path: agent.path.clone(),
                        });
                    }
                }
            },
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
        self.last_terminal_width = area.width;
        if let Mode::Overlay {
            title,
            lines,
            scroll,
            ..
        } = &self.mode
        {
            let joined = lines.join("\n");
            let rendered = render_markdown(&joined);
            let content: Vec<Line> = rendered.into_iter().skip(*scroll).collect();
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

        let show_bottom_bar = self.status.is_some()
            || matches!(
                self.mode,
                Mode::NewName(_)
                    | Mode::NewClone { .. }
                    | Mode::ConfirmReset(_)
                    | Mode::ConfirmDelete(_)
            );

        if show_bottom_bar {
            let chunks = Layout::vertical([
                Constraint::Length(1),
                Constraint::Min(8),
                Constraint::Length(1),
            ])
            .split(area);
            self.draw_header(frame, chunks[0]);
            self.draw_workspace(frame, chunks[1]);
            self.draw_bottom_bar(frame, chunks[2]);
        } else {
            let chunks =
                Layout::vertical([Constraint::Length(1), Constraint::Min(8)]).split(area);
            self.draw_header(frame, chunks[0]);
            self.draw_workspace(frame, chunks[1]);
        }
    }

    fn draw_workspace(&mut self, frame: &mut Frame, area: Rect) {
        let sidebar_width = self
            .snapshot
            .agents
            .iter()
            .map(|agent| agent.name.chars().count() + 7)
            .max()
            .unwrap_or(20)
            .clamp(20, 28)
            .min((area.width as usize / 3).max(16)) as u16;

        let columns = Layout::horizontal([
            Constraint::Length(sidebar_width),
            Constraint::Min(24),
        ])
        .split(area);

        self.draw_agents_sidebar(frame, columns[0]);

        if self.nvim.is_none() && self.side_preview && columns[1].width >= 85 {
            let right = Layout::horizontal([
                Constraint::Percentage(52),
                Constraint::Percentage(48),
            ])
            .split(columns[1]);
            self.draw_capabilities_list(frame, right[0]);
            self.draw_side_preview(frame, right[1]);
        } else {
            self.draw_capabilities_list(frame, columns[1]);
        }
    }

    fn draw_agents_sidebar(&mut self, frame: &mut Frame, area: Rect) {
        let is_focused = self.focus == FocusPane::Agents;
        let border_color = if is_focused {
            Color::Cyan
        } else {
            Color::DarkGray
        };
        let title_style = if is_focused {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(" Agents ", title_style))
            .border_style(Style::default().fg(border_color));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.height == 0 || inner.width < 4 {
            return;
        }
        let entries = self.agent_tree_entries();
        if entries.is_empty() {
            let empty = Paragraph::new(Line::from(Span::styled(
                " (empty)",
                Style::default().fg(Color::DarkGray),
            )));
            frame.render_widget(empty, inner);
            return;
        }

        let selected_entry = entries
            .iter()
            .position(|entry| matches!(entry, AgentTreeEntry::Agent { index } if *index == self.selected_agent))
            .unwrap_or(0);
        let visible_height = inner.height as usize;
        if selected_entry < self.agent_scroll {
            self.agent_scroll = selected_entry;
        } else if selected_entry >= self.agent_scroll + visible_height {
            self.agent_scroll = selected_entry + 1 - visible_height;
        }
        let end = (self.agent_scroll + visible_height).min(entries.len());
        let width = inner.width as usize;

        let mut lines = Vec::with_capacity(visible_height);
        for entry in &entries[self.agent_scroll..end] {
            match entry {
                AgentTreeEntry::Group { label } => {
                    lines.push(Line::from(Span::styled(
                        format!(" {label}"),
                        Style::default()
                            .fg(Color::Blue)
                            .add_modifier(Modifier::BOLD),
                    )));
                }
                AgentTreeEntry::Agent { index } => {
                    let agent = &self.snapshot.agents[*index];
                    let is_selected = *index == self.selected_agent;
                    let marker = if agent.parse_error.is_some() {
                        " !"
                    } else if agent.in_writable && agent.has_extensions() {
                        " *+"
                    } else if agent.in_writable {
                        " *"
                    } else if agent.has_extensions() {
                        " +"
                    } else {
                        ""
                    };
                    let prefix = if is_selected { "▸ " } else { "  " };
                    let max_name = width.saturating_sub(prefix.chars().count() + marker.len() + 1);
                    let display = format!("{prefix}{}{marker}", truncate(&agent.name, max_name));
                    let padded = format!("{display:<width$}");
                    let style = if is_selected && is_focused {
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else if is_selected {
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else if agent.parse_error.is_some() {
                        Style::default().fg(Color::Red)
                    } else {
                        Style::default().fg(Color::Gray)
                    };
                    lines.push(Line::from(Span::styled(padded, style)));
                }
            }
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_capabilities_list(&mut self, frame: &mut Frame, area: Rect) {
        let is_focused = self.focus == FocusPane::Capabilities;
        let border_color = if is_focused {
            Color::Cyan
        } else {
            Color::DarkGray
        };
        let title = match self.focused_agent() {
            Some(agent) => format!(" {} ({}) ", agent.name, agent.origin_tag()),
            None => " Capabilities ".to_owned(),
        };
        let title_style = if is_focused {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(title, title_style))
            .border_style(Style::default().fg(border_color));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.height < 3 || inner.width < 16 {
            return;
        }
        let Some(agent) = self.focused_agent().cloned() else {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "  No agent selected.",
                    Style::default().fg(Color::DarkGray),
                ))),
                inner,
            );
            return;
        };

        let width = inner.width as usize;
        let desc_line = Line::from(Span::styled(
            format!(" {}", truncate(&agent.description, width.saturating_sub(2))),
            Style::default().fg(Color::DarkGray),
        ));
        let divider = Line::from(Span::styled(
            "─".repeat(width),
            Style::default().fg(Color::DarkGray),
        ));

        let body_height = (inner.height as usize).saturating_sub(2);
        if self.rows.is_empty() {
            frame.render_widget(
                Paragraph::new(vec![
                    desc_line,
                    divider,
                    Line::from(Span::styled(
                        "  No items match filter.",
                        Style::default().fg(Color::DarkGray),
                    )),
                ]),
                inner,
            );
            return;
        }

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

        let label_col = self
            .rows
            .iter()
            .filter_map(|row| match row {
                MatrixRow::Item(item) => Some(item.label.chars().count()),
                MatrixRow::Section { .. } => None,
            })
            .max()
            .unwrap_or(16)
            .clamp(16, 24);

        let mut lines = Vec::with_capacity(body_height + 2);
        lines.push(desc_line);
        lines.push(divider);

        let row_end = (self.row_scroll + body_height).min(self.rows.len());
        for row_index in self.row_scroll..row_end {
            match &self.rows[row_index] {
                MatrixRow::Section { kind, note } => {
                    let mut spans = vec![Span::styled(
                        format!(" {}", kind.title()),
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
                    let is_selected = row_index == self.selected_row;
                    let state = self.cell_state(&agent, item);
                    let (box_text, box_style) = checkbox_parts(state, is_selected && is_focused);
                    let cursor = if is_selected && is_focused {
                        " ▸ "
                    } else if is_selected {
                        " · "
                    } else {
                        "   "
                    };
                    let label_text = truncate(&item.label, label_col);
                    let label_style = if is_selected && is_focused {
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD)
                    } else if item.kind == RowKind::BuiltinToolsToggle {
                        Style::default().fg(Color::White)
                    } else if item.provided_by.is_some() {
                        Style::default().fg(Color::DarkGray)
                    } else {
                        Style::default().fg(Color::Gray)
                    };

                    let mut spans = vec![
                        Span::styled(
                            cursor,
                            if is_selected && is_focused {
                                Style::default()
                                    .fg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::default().fg(Color::DarkGray)
                            },
                        ),
                        Span::styled(box_text, box_style),
                        Span::raw(" "),
                        Span::styled(
                            format!("{label_text:<width$}", width = label_col),
                            label_style,
                        ),
                    ];

                    let used_cols = 3 + 3 + 1 + label_col + 2;
                    let desc_budget = width.saturating_sub(used_cols);
                    if desc_budget > 6 {
                        let inline = self.inline_item_note(&agent, item);
                        spans.push(Span::raw("  "));
                        spans.push(Span::styled(
                            truncate(&inline, desc_budget),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                    lines.push(Line::from(spans));
                }
            }
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn inline_item_note(&self, agent: &AgentColumn, item: &RowItem) -> String {
        if item.kind == RowKind::BuiltinToolsToggle {
            let enabled = self
                .snapshot
                .discovered_tools
                .keys()
                .filter(|tool| agent.has_tool(tool))
                .count();
            return format!(
                "[{enabled}/{}] {}",
                self.snapshot.discovered_tools.len(),
                item.description
            );
        }
        if let Some(source) = agent.inherited_source(item.section, &item.name) {
            return format!("[from {source}] {}", item.description);
        }
        if item.section == SectionKind::Mcp
            && let Some(tools) = self.snapshot.mcp_tools.get(&item.name)
        {
            return format!("({} tools) {}", tools.len(), item.description);
        }
        item.description.clone()
    }

    fn draw_side_preview(&self, frame: &mut Frame, area: Rect) {
        let (title, markdown) = match self.preview_target {
            PreviewTarget::Row => self.build_row_markdown(),
            PreviewTarget::Agent => self.build_agent_markdown(),
        };
        let rendered = render_markdown(&markdown);
        let max_scroll = rendered.len().saturating_sub(1);
        let scroll = self.side_scroll.min(max_scroll);
        let visible: Vec<Line> = rendered.into_iter().skip(scroll).collect();
        let block = Block::default()
            .borders(Borders::ALL)
            .title(format!(" {title} "))
            .border_style(Style::default().fg(Color::DarkGray));
        let paragraph = Paragraph::new(visible)
            .block(block)
            .wrap(Wrap { trim: false });
        frame.render_widget(paragraph, area);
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
        } else {
            spans.push(Span::styled("? - help", Style::default().fg(Color::DarkGray)));
        }

        if let Err(problems) = &self.snapshot.check_summary {
            let right_text = format!(
                "✗ {} harness check error(s) (c to view) ",
                problems.len()
            );
            let left_len: usize = spans.iter().map(|span| span.content.chars().count()).sum();
            let right_len = right_text.chars().count();
            let width = area.width as usize;
            if width > left_len + right_len + 1 {
                spans.push(Span::raw(" ".repeat(width - left_len - right_len)));
            } else {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled(right_text, Style::default().fg(Color::Red)));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn draw_bottom_bar(&self, frame: &mut Frame, area: Rect) {
        let line = match &self.mode {
            Mode::NewName(buffer) => Line::from(vec![
                Span::styled(
                    " new agent: ",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(buffer.as_str()),
                Span::styled("█", Style::default().fg(Color::Yellow)),
            ]),
            Mode::NewClone { name, base } => Line::from(vec![
                Span::styled(
                    format!(" create \"{name}\" — clone from \"{base}\"? "),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("[y] clone  [n] blank  [Esc] cancel"),
            ]),
            Mode::ConfirmReset(name) => Line::from(vec![
                Span::styled(
                    format!(" reset \"{name}\" to default? "),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("[y] reset  [n] cancel"),
            ]),
            Mode::ConfirmDelete(name) => Line::from(vec![
                Span::styled(
                    format!(" delete \"{name}\"? "),
                    Style::default()
                        .fg(Color::Red)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("[y] delete  [n] cancel"),
            ]),
            _ => match &self.status {
                Some(status) => {
                    let color = if status.is_error {
                        Color::Red
                    } else {
                        Color::Green
                    };
                    Line::from(Span::styled(
                        format!(" {}", status.text),
                        Style::default().fg(color),
                    ))
                }
                None => Line::from(""),
            },
        };
        frame.render_widget(Paragraph::new(line), area);
    }
}

enum EditAction {
    Agent { name: String, source_path: PathBuf },
    Role { name: String, source_path: PathBuf },
    Skill { name: String, source_dir: PathBuf },
    Mcp { name: String, source_path: PathBuf },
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

fn run_external_action(app: &mut App, action: EditAction) {
    match action {
        EditAction::Agent { name, source_path } => {
            let destination = edit::agent_path(&app.options.writable_root, &name);
            let outcome = edit_file_in_editor(
                &source_path,
                &destination,
                &format!("{name}.md"),
                |draft| read_agent(draft).map(|_| ()),
            );
            report_edit_outcome(app, &name, Some(&name), outcome);
        }
        EditAction::Role { name, source_path } => {
            let destination = app
                .options
                .writable_root
                .join(ROLES_DIR)
                .join(format!("{name}{ROLE_SUFFIX}"));
            let outcome = edit_file_in_editor(
                &source_path,
                &destination,
                &format!("{name}{ROLE_SUFFIX}"),
                |draft| read_role(draft).map(|_| ()),
            );
            report_edit_outcome(app, &name, None, outcome);
        }
        EditAction::Skill { name, source_dir } => {
            let source_file = source_dir.join(SKILL_FILE);
            let destination_dir = app.options.writable_root.join(SKILLS_DIR).join(&name);
            let destination = destination_dir.join(SKILL_FILE);
            let outcome = edit_skill_in_editor(&name, &source_dir, &source_file, &destination_dir, &destination);
            report_edit_outcome(app, &name, None, outcome);
        }
        EditAction::Mcp { name, source_path } => {
            let destination = app.options.writable_root.join(MCP_FILE);
            let outcome = edit_file_in_editor(
                &source_path,
                &destination,
                MCP_FILE,
                |draft| read_mcp(draft).map(|_| ()),
            );
            report_edit_outcome(app, &name, None, outcome);
        }
    }
}

fn report_edit_outcome(
    app: &mut App,
    label: &str,
    focus_agent: Option<&str>,
    outcome: Result<EditOutcome, HarnessError>,
) {
    match outcome {
        Ok(EditOutcome::Unchanged) => {
            app.set_status(format!("{label}: no changes"), false);
        }
        Ok(EditOutcome::Saved(path)) => {
            app.reload(focus_agent);
            app.set_status(format!("saved {label} → {}", compact_path(&path)), false);
        }
        Err(error) => {
            app.set_status(format!("edit failed: {error}"), true);
        }
    }
}

enum EditOutcome {
    Unchanged,
    Saved(PathBuf),
}

fn edit_file_in_editor<F>(
    source_path: &Path,
    destination: &Path,
    draft_name: &str,
    validate: F,
) -> Result<EditOutcome, HarnessError>
where
    F: Fn(&Path) -> Result<(), HarnessError>,
{
    let original = if source_path.is_file() {
        fs::read_to_string(source_path)
            .map_err(|error| HarnessError::new(source_path, None, error.to_string()))?
    } else {
        "{\n  \"mcpServers\": {}\n}\n".to_owned()
    };

    let staging_dir = make_staging_dir()?;
    let draft = staging_dir.join(draft_name);
    if let Some(parent) = draft.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| HarnessError::new(parent, None, error.to_string()))?;
    }
    fs::write(&draft, &original)
        .map_err(|error| HarnessError::new(&draft, None, error.to_string()))?;

    let result = run_editor_loop(&draft, &original, validate, |edited| {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| HarnessError::new(parent, None, error.to_string()))?;
        }
        fs::write(destination, edited)
            .map_err(|error| HarnessError::new(destination, None, error.to_string()))?;
        Ok(destination.to_path_buf())
    });

    let _ = fs::remove_dir_all(&staging_dir);
    result
}

fn edit_skill_in_editor(
    name: &str,
    source_dir: &Path,
    source_file: &Path,
    destination_dir: &Path,
    destination_file: &Path,
) -> Result<EditOutcome, HarnessError> {
    let original = fs::read_to_string(source_file)
        .map_err(|error| HarnessError::new(source_file, None, error.to_string()))?;

    let staging_dir = make_staging_dir()?;
    let staged_skill_dir = staging_dir.join(name);
    fs::create_dir_all(&staged_skill_dir)
        .map_err(|error| HarnessError::new(&staged_skill_dir, None, error.to_string()))?;
    let draft = staged_skill_dir.join(SKILL_FILE);
    fs::write(&draft, &original)
        .map_err(|error| HarnessError::new(&draft, None, error.to_string()))?;

    let result = run_editor_loop(
        &draft,
        &original,
        |draft_path| read_skill(draft_path.parent().unwrap()).map(|_| ()),
        |edited| {
            // Preserve sibling scripts/templates when copying a shipped skill into the writable root.
            if source_dir != destination_dir && !destination_dir.exists() {
                copy_dir_recursive(source_dir, destination_dir)?;
            } else {
                fs::create_dir_all(destination_dir)
                    .map_err(|error| HarnessError::new(destination_dir, None, error.to_string()))?;
            }
            fs::write(destination_file, edited)
                .map_err(|error| HarnessError::new(destination_file, None, error.to_string()))?;
            Ok(destination_file.to_path_buf())
        },
    );

    let _ = fs::remove_dir_all(&staging_dir);
    result
}

fn make_staging_dir() -> Result<PathBuf, HarnessError> {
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
    Ok(staging_dir)
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<(), HarnessError> {
    fs::create_dir_all(destination)
        .map_err(|error| HarnessError::new(destination, None, error.to_string()))?;
    for entry in fs::read_dir(source)
        .map_err(|error| HarnessError::new(source, None, error.to_string()))?
    {
        let entry = entry.map_err(|error| HarnessError::new(source, None, error.to_string()))?;
        let source_child = entry.path();
        let target_child = destination.join(entry.file_name());
        if source_child.is_dir() {
            copy_dir_recursive(&source_child, &target_child)?;
        } else {
            fs::copy(&source_child, &target_child)
                .map_err(|error| HarnessError::new(&target_child, None, error.to_string()))?;
        }
    }
    Ok(())
}

fn run_editor_loop<V, S>(
    draft: &Path,
    original: &str,
    validate: V,
    save: S,
) -> Result<EditOutcome, HarnessError>
where
    V: Fn(&Path) -> Result<(), HarnessError>,
    S: Fn(&str) -> Result<PathBuf, HarnessError>,
{
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "nvim".to_owned());

    loop {
        Command::new("sh")
            .arg("-c")
            .arg(format!("{editor} \"$1\""))
            .arg("tx-harness-editor")
            .arg(draft)
            .status()
            .map_err(|error| HarnessError::new(draft, None, format!("editor {editor:?}: {error}")))?;
        let edited = fs::read_to_string(draft)
            .map_err(|error| HarnessError::new(draft, None, error.to_string()))?;
        if edited == original {
            return Ok(EditOutcome::Unchanged);
        }
        match validate(draft) {
            Ok(()) => {
                let path = save(&edited)?;
                return Ok(EditOutcome::Saved(path));
            }
            Err(error) => {
                eprintln!("\ntx-harness: {error}");
                eprint!("[e]dit again / [d]iscard? ");
                let _ = io::Write::flush(&mut io::stderr());
                let mut answer = String::new();
                if io::stdin().read_line(&mut answer).is_err()
                    || !answer.trim().eq_ignore_ascii_case("e")
                {
                    return Err(error);
                }
            }
        }
    }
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

    let live_claude_tools = previous_discovery
        .map(|previous| previous.claude_tools.clone())
        .unwrap_or_default();
    let mut discovered_tools: BTreeMap<String, String> = if !live_claude_tools.is_empty() {
        live_claude_tools.clone()
    } else {
        DEFAULT_CLAUDE_TOOLS
            .iter()
            .map(|(name, description)| ((*name).to_owned(), (*description).to_owned()))
            .collect()
    };

    let mut agents = Vec::new();
    for (name, paths) in origins {
        let winning = paths.last().cloned().unwrap_or_default();
        let expected_writable = edit::agent_path(writable_root, &name);
        let in_writable = winning == expected_writable;
        let has_lower = paths.iter().any(|path| path != &expected_writable);
        match read_agent(&winning) {
            Ok(definition) => {
                let mut fragment_paths = Vec::new();
                let mut local_paths = Vec::new();
                let mut inherited_roles = BTreeMap::new();
                let mut inherited_tools = BTreeMap::new();
                let mut inherited_mcp_servers = BTreeMap::new();
                let mut inherited_skills = BTreeMap::new();
                let mut parse_error = None;

                if let Ok((_, extensions)) = harness.agent_extension_paths(&name) {
                    for (is_local, ext_path) in extensions {
                        let label = fragment_label(&ext_path, is_local);
                        if is_local {
                            local_paths.push(ext_path.clone());
                        } else {
                            fragment_paths.push(ext_path.clone());
                        }
                        match read_agent_fragment(&ext_path) {
                            Ok(fragment) => {
                                for role in fragment.roles {
                                    if !definition.roles.contains(&role) {
                                        inherited_roles.entry(role).or_insert_with(|| label.clone());
                                    }
                                }
                                for tool in fragment.tools {
                                    discovered_tools.entry(tool.clone()).or_insert_with(|| {
                                        known_claude_tool_description(&tool)
                                            .unwrap_or("Tool referenced by agent definition")
                                            .to_owned()
                                    });
                                    if !definition.tools.contains(&tool) {
                                        inherited_tools.entry(tool).or_insert_with(|| label.clone());
                                    }
                                }
                                for server in fragment.mcp_servers {
                                    if !definition.mcp_servers.contains(&server) {
                                        inherited_mcp_servers
                                            .entry(server)
                                            .or_insert_with(|| label.clone());
                                    }
                                }
                                for skill in fragment.skills {
                                    if !definition.skills.contains(&skill) {
                                        inherited_skills
                                            .entry(skill)
                                            .or_insert_with(|| label.clone());
                                    }
                                }
                            }
                            Err(error) => {
                                if parse_error.is_none() {
                                    parse_error = Some(error.to_string());
                                }
                            }
                        }
                    }
                }

                for tool in &definition.tools {
                    discovered_tools.entry(tool.clone()).or_insert_with(|| {
                        known_claude_tool_description(tool)
                            .unwrap_or("Tool referenced by agent definition")
                            .to_owned()
                    });
                }
                for role_name in definition.roles.iter().chain(inherited_roles.keys()) {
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
                    fragment_paths,
                    local_paths,
                    in_writable,
                    has_lower,
                    roles: definition.roles,
                    tools: definition.tools,
                    mcp_servers: definition.mcp_servers,
                    skills: definition.skills,
                    inherited_roles,
                    inherited_tools,
                    inherited_mcp_servers,
                    inherited_skills,
                    parse_error,
                });
            }
            Err(error) => {
                agents.push(AgentColumn {
                    name,
                    description: "(invalid — press e to fix)".to_owned(),
                    path: winning,
                    fragment_paths: Vec::new(),
                    local_paths: Vec::new(),
                    in_writable,
                    has_lower,
                    roles: Vec::new(),
                    tools: Vec::new(),
                    mcp_servers: Vec::new(),
                    skills: Vec::new(),
                    inherited_roles: BTreeMap::new(),
                    inherited_tools: BTreeMap::new(),
                    inherited_mcp_servers: BTreeMap::new(),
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
        live_claude_tools,
        mcp_tools: previous_discovery
            .map(|discovery| discovery.mcp_tools.clone())
            .unwrap_or_default(),
        mcp_notes: previous_discovery
            .map(|discovery| discovery.mcp_notes.clone())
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

/// Parses `tx harness ls tools` output into Claude built-in tools and per-MCP-server tool lists.
fn parse_tools_listing(output: &str) -> ToolsDiscovery {
    enum ListingSection {
        None,
        Claude,
        OtherEngine,
        Mcp(String),
    }

    let mut discovery = ToolsDiscovery::default();
    let mut section = ListingSection::None;
    for raw in output.lines() {
        let line = raw.trim_end();
        if line.is_empty() {
            continue;
        }
        if let Some(comment) = line.strip_prefix('#') {
            if let ListingSection::Mcp(server) = &section
                && let Some(reason) = comment.trim().strip_prefix("no tools listed:")
            {
                let reason = reason.trim();
                if !reason.is_empty() {
                    discovery
                        .mcp_notes
                        .insert(server.clone(), reason.to_owned());
                }
            }
            continue;
        }
        if let Some(heading) = line.strip_suffix(':') {
            if let Some(server) = heading.strip_prefix("mcp ") {
                section = ListingSection::Mcp(server.trim().to_owned());
            } else if heading == CLAUDE_ENGINE || heading.starts_with("claude ") {
                section = ListingSection::Claude;
            } else {
                section = ListingSection::OtherEngine;
            }
            continue;
        }
        if let Some((name, description)) = line.split_once('\t') {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let note = description.trim();
            match &section {
                ListingSection::Mcp(server) => {
                    discovery
                        .mcp_tools
                        .entry(server.clone())
                        .or_default()
                        .push((name.to_owned(), note.to_owned()));
                }
                ListingSection::Claude => {
                    let resolved = match known_claude_tool_description(name) {
                        Some(known) if note.is_empty() || note == "built-in" => known.to_owned(),
                        Some(known) if note.starts_with("built-in, ") => {
                            let qualifier = note.trim_start_matches("built-in, ").trim();
                            format!("{known} ({qualifier})")
                        }
                        _ if !note.is_empty() => note.to_owned(),
                        _ => "Claude built-in tool".to_owned(),
                    };
                    discovery
                        .claude_tools
                        .entry(name.to_owned())
                        .or_insert(resolved);
                }
                ListingSection::None | ListingSection::OtherEngine => {}
            }
        }
    }
    discovery
}

fn checkbox_parts(state: CellState, highlighted: bool) -> (&'static str, Style) {
    let text = match state {
        CellState::Direct => "[●]",
        CellState::Partial => "[◐]",
        CellState::Inherited => "[○]",
        CellState::Off => "[ ]",
    };
    let style = if highlighted {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        match state {
            CellState::Direct => Style::default().fg(Color::Green),
            CellState::Partial => Style::default().fg(Color::Yellow),
            CellState::Inherited => Style::default().fg(Color::Cyan),
            CellState::Off => Style::default().fg(Color::DarkGray),
        }
    };
    (text, style)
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
claude (Claude Code 2.1.352):
Bash\tbuilt-in
AskUserQuestion\tbuilt-in, interactive only
Read\tRead files
# note

codex (the Claude names it switches off when left out):
Task\t-c features.multi_agent_v2.disable_native_tools=true

mcp linear:
list_issues\tList Linear issues
create_issue\tCreate an issue

mcp locked:
# no tools listed: auth required
";
        let parsed = parse_tools_listing(sample);
        assert_eq!(
            parsed.claude_tools.get("Bash").map(String::as_str),
            Some("Run shell commands")
        );
        assert_eq!(
            parsed
                .claude_tools
                .get("AskUserQuestion")
                .map(String::as_str),
            Some("Ask the operator structured questions (interactive only)")
        );
        assert_eq!(
            parsed.claude_tools.get("Read").map(String::as_str),
            Some("Read files")
        );
        assert!(!parsed.claude_tools.contains_key("Task"));
        assert_eq!(
            parsed.mcp_tools.get("linear"),
            Some(&vec![
                ("list_issues".to_owned(), "List Linear issues".to_owned()),
                ("create_issue".to_owned(), "Create an issue".to_owned()),
            ])
        );
        assert_eq!(
            parsed.mcp_notes.get("locked").map(String::as_str),
            Some("auth required")
        );
    }

    #[test]
    fn app_hides_claude_tools_behind_builtin_toggle_and_prefixes_them() {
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
            nvim_server: None,
            nvim_pane: false,
            nvim_args: Vec::new(),
        })
        .unwrap();
        app.focus = FocusPane::Capabilities;

        assert_eq!(app.snapshot.agents.len(), 1);
        assert_eq!(
            app.snapshot.agents[0].inherited_skills.get("tx-artifacts"),
            Some(&"COMMON".to_owned())
        );

        // Section order: Roles -> Skills -> MCP -> Built-in tools (at the bottom).
        let sections: Vec<SectionKind> = app
            .rows
            .iter()
            .filter_map(|row| match row {
                MatrixRow::Section { kind, .. } => Some(*kind),
                MatrixRow::Item(_) => None,
            })
            .collect();
        assert_eq!(
            sections,
            vec![SectionKind::Roles, SectionKind::Skills, SectionKind::Tools]
        );

        // By default individual claude tools are hidden behind the `Built-in tools` toggle row.
        assert!(!app.rows.iter().any(|row| {
            matches!(row, MatrixRow::Item(item) if item.kind == RowKind::Tool)
        }));
        let toggle_index = app
            .rows
            .iter()
            .position(|row| {
                matches!(row, MatrixRow::Item(item) if item.kind == RowKind::BuiltinToolsToggle)
            })
            .unwrap();
        app.selected_row = toggle_index;
        assert_eq!(
            app.cell_state(&app.snapshot.agents[0], app.focused_item().unwrap()),
            CellState::Partial
        );

        // Press `Enter` on `built-in tools` to expand claude-prefixed rows.
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let bash_index = app
            .rows
            .iter()
            .position(|row| {
                matches!(
                    row,
                    MatrixRow::Item(item)
                        if item.kind == RowKind::Tool
                            && item.name == "Bash"
                            && item.label == "claude:Bash"
                )
            })
            .unwrap();
        app.selected_row = bash_index;
        app.toggle_focused_cell();

        assert!(user.path().join("agents/developer.md").is_file());
        assert!(!app.snapshot.agents[0].tools.contains(&"Bash".to_owned()));
        assert_eq!(app.snapshot.agents[0].origin_tag(), "override");

        // Press `t` to collapse back; cursor falls back onto `built-in tools`.
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        assert_eq!(
            app.focused_item().map(|item| item.kind),
            Some(RowKind::BuiltinToolsToggle)
        );

        // Press `Space` on `built-in tools` to enable all claude built-in tools, then disable all.
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert_eq!(
            app.cell_state(&app.snapshot.agents[0], app.focused_item().unwrap()),
            CellState::Direct
        );
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert_eq!(
            app.cell_state(&app.snapshot.agents[0], app.focused_item().unwrap()),
            CellState::Off
        );
        assert!(app.snapshot.agents[0].tools.is_empty());
    }

    #[test]
    fn row_preview_shows_skill_content_and_tab_flips_to_agent_and_edit_targets_row() {
        let shipped = TempDir::new().unwrap();
        let user = TempDir::new().unwrap();
        write_file(
            &shipped.path().join("roles/COMMON.md"),
            "---\nskills: [tx-artifacts]\n---\nCommon rules.\n",
        );
        write_file(
            &shipped.path().join("skills/tx-artifacts/SKILL.md"),
            "---\nname: tx-artifacts\ndescription: Artifacts skill\n---\nDetailed artifact instructions.\n",
        );
        write_file(
            &shipped.path().join("mcp.json"),
            r#"{"mcpServers":{"linear":{"type":"http","url":"https://mcp.linear.app/mcp"}}}"#,
        );
        write_file(
            &shipped.path().join("agents/developer.md"),
            "---\nname: developer\ndescription: Dev\ntools: [Bash, Read]\nroles: [COMMON]\nmcpServers: [linear]\n---\nDev prompt.\n",
        );

        let harness = Harness::new([shipped.path().to_path_buf(), user.path().to_path_buf()]);
        let mut app = App::new(UiOptions {
            harness,
            writable_root: user.path().to_path_buf(),
            tools_command: None,
            nvim_server: None,
            nvim_pane: false,
            nvim_args: Vec::new(),
        })
        .unwrap();
        app.focus = FocusPane::Capabilities;

        let skill_index = app
            .rows
            .iter()
            .position(|row| matches!(row, MatrixRow::Item(item) if item.section == SectionKind::Skills && item.name == "tx-artifacts"))
            .unwrap();
        app.selected_row = skill_index;

        // `v` previews the skill's SKILL.md content.
        app.open_preview(PreviewTarget::Row);
        match &app.mode {
            Mode::Overlay {
                title,
                lines,
                preview,
                ..
            } => {
                assert_eq!(*preview, Some(PreviewTarget::Row));
                assert!(title.contains("tx-artifacts"), "{title}");
                assert!(
                    lines.iter().any(|line| line.contains("Detailed artifact instructions.")),
                    "{lines:?}"
                );
            }
            other => panic!("expected overlay, got {other:?}"),
        }

        // `Tab` inside preview flips to the focused agent.
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        match &app.mode {
            Mode::Overlay {
                title,
                lines,
                preview,
                ..
            } => {
                assert_eq!(*preview, Some(PreviewTarget::Agent));
                assert!(title.contains("developer"), "{title}");
                assert!(lines.iter().any(|line| line.contains("Dev prompt.")), "{lines:?}");
            }
            other => panic!("expected agent overlay, got {other:?}"),
        }

        // `Esc` returns to normal mode, `e` (when focused in Capabilities) returns EditSkill.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.mode, Mode::Normal);
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        assert!(matches!(
            action,
            Some(EditAction::Skill { ref name, .. }) if name == "tx-artifacts"
        ));

        // `h` returns focus to Agents sidebar and switches preview + `e` to the agent.
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::Agents);
        assert_eq!(app.preview_target, PreviewTarget::Agent);
        let agent_action = app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        assert!(matches!(
            agent_action,
            Some(EditAction::Agent { ref name, .. }) if name == "developer"
        ));

        // `l` returns focus to Capabilities and switches preview back to focused row.
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::Capabilities);
        assert_eq!(app.preview_target, PreviewTarget::Row);

        // `?` opens the help overlay and `?` again closes it.
        app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Overlay { ref title, .. } if title.contains("Help")));
        app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn agent_dropin_capabilities_render_as_inherited_and_compose_preview() {
        let shipped = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        write_file(&shipped.path().join("roles/COMMON.md"), "Common.\n");
        write_file(
            &shipped.path().join("skills/tx-tune/SKILL.md"),
            "---\nname: tx-tune\ndescription: Tune skill\n---\nTune instructions.\n",
        );
        write_file(
            &shipped.path().join("agents/developer.md"),
            "---\nname: developer\ndescription: Dev\ntools: [Read]\nroles: [COMMON]\n---\nBase prompt.\n",
        );
        write_file(
            &project.path().join("agents/developer.d/tx-ide.md"),
            "---\nskills: [tx-tune]\ntools: [Bash]\n---\nRepo conventions.\n",
        );

        let harness = Harness::new([shipped.path().to_path_buf(), project.path().to_path_buf()]);
        let mut app = App::new(UiOptions {
            harness,
            writable_root: project.path().to_path_buf(),
            tools_command: None,
            nvim_server: None,
            nvim_pane: false,
            nvim_args: Vec::new(),
        })
        .unwrap();

        let agent = &app.snapshot.agents[0];
        assert!(agent.has_extensions());
        assert_eq!(
            agent.inherited_skills.get("tx-tune").map(String::as_str),
            Some("developer.d/tx-ide.md")
        );
        assert_eq!(
            agent.inherited_tools.get("Bash").map(String::as_str),
            Some("developer.d/tx-ide.md")
        );

        let skill_index = app
            .rows
            .iter()
            .position(|row| matches!(row, MatrixRow::Item(item) if item.section == SectionKind::Skills && item.name == "tx-tune"))
            .unwrap();
        app.focus = FocusPane::Capabilities;
        app.selected_row = skill_index;
        assert_eq!(
            app.cell_state(&app.snapshot.agents[0], app.focused_item().unwrap()),
            CellState::Inherited
        );

        // Toggling a drop-in capability explains its source instead of writing to the base file.
        app.toggle_focused_cell();
        assert!(!project.path().join("agents/developer.md").exists());
        assert!(
            app.status
                .as_ref()
                .is_some_and(|status| status.text.contains("developer.d/tx-ide.md"))
        );

        // Agent markdown preview composes base + fragment paths + merged prompt.
        let (_, markdown) = app.build_agent_markdown();
        assert!(markdown.contains("Drop-in fragments"), "{markdown}");
        assert!(markdown.contains("Base prompt."), "{markdown}");
        assert!(markdown.contains("Repo conventions."), "{markdown}");
    }
}
