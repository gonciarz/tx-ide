//! `tx tune ui <agent>`: a ratatui screen over one agent's toggles and its definition's toggles,
//! calling [`crate::toggles`] and [`crate::diagnose`] in-process and talking to `tx-assistant`
//! through `tx assistant ask` + its live transcript.

mod assistant;

use std::io;
use std::time::Duration;

use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use tx_client::tmux::{Ui, shell_quote};
use tx_core::{Agent, LlmEngineState, TxCore, VerbError, VerbIo};

use crate::diagnose::{self, DiagnoseReport};
use crate::output::{duration, percent, thousands};
use crate::probe::report::estimate;
use crate::toggles::{self, Listing, Source, Target, ToggleState};

const USAGE: &str = "usage: tx tune ui <agent>\n";
const AGENT_ID_OPTION: &str = "@tx-id";
const POPUP_COLUMNS: &str = "104";
const POPUP_ROWS: &str = "32";
const POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Agent,
    Definition,
}

struct App {
    agent: Agent,
    scope: Scope,
    listing: Listing,
    selected: usize,
    diagnosis: Option<String>,
    status: Option<String>,
    input_mode: bool,
    input: String,
    assistant: Option<assistant::Watch>,
}

impl App {
    fn new(agent: Agent, listing: Listing) -> Self {
        Self {
            agent,
            scope: Scope::Agent,
            listing,
            selected: 0,
            diagnosis: None,
            status: None,
            input_mode: false,
            input: String::new(),
            assistant: None,
        }
    }

    fn target(&self) -> Target {
        match self.scope {
            Scope::Agent => Target::Agent(Box::new(self.agent.clone())),
            Scope::Definition => Target::Definition(self.listing.definition.clone()),
        }
    }

    fn selected_toggle(&self) -> Option<&ToggleState> {
        self.listing.toggles.get(self.selected)
    }

    /// Refreshes the agent record and listing, preserving measured figures on the same scope.
    fn reload(&mut self, core: &TxCore, keep_measurements: bool) {
        if let Ok(agent) = core.get_agent(&self.agent.id) {
            self.agent = agent;
        }
        let Ok(mut fresh) = toggles::list(core, &self.target()) else {
            return;
        };
        if keep_measurements {
            fresh.fixed = self.listing.fixed;
            for toggle in &mut fresh.toggles {
                if let Some(previous) = self
                    .listing
                    .toggles
                    .iter()
                    .find(|item| item.name == toggle.name)
                {
                    toggle.cost_characters = previous.cost_characters;
                }
            }
        }
        self.listing = fresh;
        if !self.listing.toggles.is_empty() && self.selected >= self.listing.toggles.len() {
            self.selected = self.listing.toggles.len() - 1;
        }
    }

    fn pending_count(&self) -> usize {
        self.listing
            .toggles
            .iter()
            .filter(|toggle| toggle.pending.is_some())
            .count()
    }

    /// Projected fixed `~tokens` after pending changes, when baseline and toggle costs are known.
    fn projected_tokens(&self) -> Option<u64> {
        let baseline = self.listing.fixed?.characters as i64;
        let mut delta = 0_i64;
        for toggle in &self.listing.toggles {
            let Some(pending) = &toggle.pending else {
                continue;
            };
            let cost = toggle.cost_characters?;
            match (toggle.on, pending.on) {
                (true, false) => delta -= cost,
                (false, true) => delta += cost,
                _ => {}
            }
        }
        Some(estimate((baseline + delta).max(0) as u64))
    }
}

/// Entry point for `tx tune ui <agent>` and `tx tune ui --open <pane> <client>` (prefix+u).
pub fn run(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    match argv {
        [flag, pane, client] if flag == "--open" => open_popup(core, pane, client),
        [name] if !name.starts_with('-') => run_screen(core, name),
        _ => {
            let _ = io.stderr.write_all(USAGE.as_bytes());
            Ok(2)
        }
    }
}

/// Resolves the agent in `pane` (nested session first) and opens `tx tune ui <id>` in a popup.
fn open_popup(core: &TxCore, pane: &str, client: &str) -> Result<i32, VerbError> {
    let ui = Ui::from_core(core);
    let session = ui
        .inner_for_pane(pane)
        .or_else(|| ui.display_message("#{session_name}", Some(pane)));
    let agent_id = session
        .as_deref()
        .and_then(|name| ui.session_option(name, AGENT_ID_OPTION))
        .and_then(|id| core.resolve(&id).ok());
    let Some(agent_id) = agent_id else {
        let _ = ui.run(&[
            "display-message",
            "-c",
            client,
            "tx tune: not an agent pane",
        ]);
        return Ok(0);
    };
    let mut parts = vec![shell_quote(&tx_core::sdk::tx_bin().to_string_lossy())];
    for argument in core.config().cli_arguments() {
        parts.push(shell_quote(&argument));
    }
    parts.push("tune".to_owned());
    parts.push("ui".to_owned());
    parts.push(shell_quote(agent_id.as_str()));
    let command = parts.join(" ");
    ui.display_popup(client, POPUP_COLUMNS, POPUP_ROWS, "tune", &command)
        .map_err(|error| VerbError::Failed(error.to_string()))?;
    Ok(0)
}

fn run_screen(core: &TxCore, name: &str) -> Result<i32, VerbError> {
    let target = toggles::agent(core, name)?;
    let Target::Agent(agent) = target else {
        return Err(VerbError::Failed(format!(
            "tune ui: {name:?} is not an agent"
        )));
    };
    let listing = toggles::list(core, &Target::Agent(agent.clone()))?;
    let mut app = App::new(*agent, listing);
    let mut terminal =
        ratatui::try_init().map_err(|error| VerbError::Failed(format!("terminal: {error}")))?;
    let outcome = event_loop(&mut terminal, core, &mut app);
    ratatui::restore();
    outcome.map_err(|error| VerbError::Failed(error.to_string()))?;
    Ok(0)
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    core: &TxCore,
    app: &mut App,
) -> io::Result<()> {
    loop {
        terminal.draw(|frame| draw(frame, app))?;
        if event::poll(POLL_INTERVAL)? {
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            if handle_key(terminal, core, app, key)? {
                return Ok(());
            }
        } else {
            // Re-read pending changes (so assistant changes appear live) and poll the assistant.
            app.reload(core, true);
            if let Some(watch) = &mut app.assistant {
                watch.poll(core);
            }
        }
    }
}

/// Returns `true` when the operator asked to leave the screen.
fn handle_key(
    terminal: &mut ratatui::DefaultTerminal,
    core: &TxCore,
    app: &mut App,
    key: KeyEvent,
) -> io::Result<bool> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Ok(true);
    }
    if app.input_mode {
        match key.code {
            KeyCode::Esc => {
                app.input_mode = false;
                app.input.clear();
            }
            KeyCode::Enter => {
                let question = app.input.trim().to_owned();
                app.input_mode = false;
                app.input.clear();
                if !question.is_empty() {
                    app.assistant = Some(assistant::Watch::ask(core, &app.listing, &question));
                    app.status = None;
                }
            }
            KeyCode::Backspace => {
                app.input.pop();
            }
            KeyCode::Char(character) => {
                app.input.push(character);
            }
            _ => {}
        }
        return Ok(false);
    }

    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => return Ok(true),
        KeyCode::Char('j') | KeyCode::Down if !app.listing.toggles.is_empty() => {
            app.selected = (app.selected + 1).min(app.listing.toggles.len() - 1);
        }
        KeyCode::Char('k') | KeyCode::Up => {
            app.selected = app.selected.saturating_sub(1);
        }
        KeyCode::Char(' ') => {
            if let Some(toggle) = app.selected_toggle().cloned() {
                let next_on = !toggle
                    .pending
                    .as_ref()
                    .map_or(toggle.on, |pending| pending.on);
                match toggles::set(core, &app.target(), toggle.name, next_on) {
                    Ok(()) => {
                        app.status = None;
                        app.reload(core, true);
                    }
                    Err(error) => app.status = Some(error.to_string()),
                }
            }
        }
        KeyCode::Tab => {
            if app.scope == Scope::Agent && app.listing.definition.is_empty() {
                app.status = Some("this agent has no definition".to_owned());
            } else {
                app.scope = match app.scope {
                    Scope::Agent => Scope::Definition,
                    Scope::Definition => Scope::Agent,
                };
                app.status = None;
                app.reload(core, false);
            }
        }
        KeyCode::Char('m') => {
            app.status = Some("measuring with probe (a few seconds per toggle)…".to_owned());
            terminal.draw(|frame| draw(frame, app))?;
            let target = app.target();
            match toggles::measure(core, &target, &mut app.listing) {
                Ok(()) => app.status = Some("measured".to_owned()),
                Err(error) => app.status = Some(error.to_string()),
            }
        }
        KeyCode::Char('d') => match diagnose::diagnose_agent(core, &app.agent) {
            Ok(report) => {
                app.diagnosis = Some(format_diagnosis(&report));
                app.status = None;
            }
            Err(error) => app.status = Some(error.to_string()),
        },
        KeyCode::Char('s') => match toggles::apply(core, &app.target()) {
            Ok(changes) if changes.is_empty() => {
                app.status = Some("nothing pending to apply".to_owned());
            }
            Ok(changes) => {
                app.status = Some(format!(
                    "applied {} change(s) (applies at next launch)",
                    changes.len()
                ));
                app.reload(core, true);
            }
            Err(error) => app.status = Some(error.to_string()),
        },
        KeyCode::Char('R') => {
            apply_and_respawn(core, app);
        }
        KeyCode::Char('x') => match toggles::discard(core, &app.target()) {
            Ok(()) => {
                app.status = Some("pending changes discarded".to_owned());
                app.reload(core, true);
            }
            Err(error) => app.status = Some(error.to_string()),
        },
        KeyCode::Char('/') => {
            app.input_mode = true;
            app.input.clear();
        }
        _ => {}
    }
    Ok(false)
}

fn apply_and_respawn(core: &TxCore, app: &mut App) {
    let refreshed = match core.refresh_agent(&app.agent.id) {
        Ok(outcome) => outcome.agent().clone(),
        Err(error) => {
            app.status = Some(error.to_string());
            return;
        }
    };
    app.agent = refreshed;
    if !matches!(
        app.agent.state,
        LlmEngineState::Idle | LlmEngineState::Ended
    ) {
        app.status = Some(format!(
            "respawn refused: agent is {} (must be idle or ended)",
            app.agent.state.as_str()
        ));
        return;
    }
    if let Err(error) = toggles::apply(core, &app.target()) {
        app.status = Some(error.to_string());
        return;
    }
    // Core respawns an ended agent only: an idle one is stopped first, and its process waited
    // for. A killed engine still runs its end-of-session hook, and one that arrives after the
    // respawn marks the new run ended.
    if app.agent.state == LlmEngineState::Idle {
        let process = engine_process(core, &app.agent);
        if let Err(error) = core.stop_agent(&app.agent.id) {
            app.status = Some(error.to_string());
            return;
        }
        if let Some(process) = process {
            wait_for_exit(&process);
        }
    }
    match core.respawn_agent(&app.agent.id) {
        Ok(respawned) => {
            app.agent = respawned;
            app.status = Some("applied and respawned".to_owned());
            app.reload(core, true);
        }
        Err(error) => app.status = Some(error.to_string()),
    }
}

/// The process id of the engine in the agent's pane.
fn engine_process(core: &TxCore, agent: &Agent) -> Option<String> {
    let location = core.get_execution_location(&agent.id).ok()?;
    let output = std::process::Command::new("tmux")
        .arg("-S")
        .arg(location.socket)
        .args([
            "display-message",
            "-p",
            "-t",
            &location.pane_target,
            "#{pane_pid}",
        ])
        .output()
        .ok()?;
    let process = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!process.is_empty()).then_some(process)
}

/// Waits until `process` is gone, at most as long as an engine's hooks may take.
fn wait_for_exit(process: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", process])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    while alive() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn draw(frame: &mut Frame<'_>, app: &App) {
    let status_height = u16::from(app.status.is_some());
    let [header, middle, assistant_area, status_area, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Fill(1),
        Constraint::Length(7),
        Constraint::Length(status_height),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    render_header(frame, header, app);

    let [left, right] =
        Layout::horizontal([Constraint::Percentage(54), Constraint::Percentage(46)]).areas(middle);
    render_toggles(frame, left, app);
    render_detail(frame, right, app);
    render_assistant(frame, assistant_area, app);

    if let Some(message) = &app.status {
        frame.render_widget(
            Line::styled(message.as_str(), Style::new().fg(Color::Yellow)),
            status_area,
        );
    }

    let hint = if app.input_mode {
        "Enter send to tx-assistant · Esc cancel"
    } else {
        "space toggle · Tab scope · m measure · d diagnose · / ask · s apply · R apply+respawn · x discard · Esc"
    };
    frame.render_widget(
        Line::styled(hint, Style::new().add_modifier(Modifier::DIM)),
        footer,
    );
}

fn render_header(frame: &mut Frame<'_>, area: ratatui::layout::Rect, app: &App) {
    let title = match app.scope {
        Scope::Agent => app.agent.name.clone(),
        Scope::Definition => app.listing.definition.clone(),
    };
    let mut left_parts = vec![title, app.listing.engine.clone()];
    if let Some(model) = &app.listing.model {
        left_parts.push(model.clone());
    }
    if let Some(effort) = &app.listing.effort {
        left_parts.push(format!("effort {effort}"));
    }
    if app.scope == Scope::Agent {
        left_parts.push(app.agent.state.as_str().to_owned());
    }

    let (agent_style, definition_style, definition_label) = match app.scope {
        Scope::Agent => (
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            Style::new().add_modifier(Modifier::DIM),
            "definition",
        ),
        Scope::Definition => (
            Style::new().add_modifier(Modifier::DIM),
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            "[definition · shared]",
        ),
    };
    let agent_label = match app.scope {
        Scope::Agent => "[agent]",
        Scope::Definition => "agent",
    };

    let top = Line::from(vec![
        Span::styled(
            left_parts.join(" · "),
            Style::new().add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(agent_label, agent_style),
        Span::raw(" "),
        Span::styled(definition_label, definition_style),
    ]);

    let pending_count = app.pending_count();
    let second = match app.listing.fixed {
        Some(fixed) => {
            let mut text = format!(
                "fixed context {} chars (~{} tokens)",
                thousands(fixed.characters),
                thousands(fixed.tokens_estimate)
            );
            if pending_count > 0 {
                if let Some(projected) = app.projected_tokens() {
                    text.push_str(&format!(
                        " → ~{} tokens after {pending_count} pending",
                        thousands(projected)
                    ));
                } else {
                    text.push_str(&format!(" · {pending_count} pending"));
                }
            }
            Line::from(text)
        }
        None => {
            let mut text = String::from("fixed context: not measured (press m)");
            if pending_count > 0 {
                text.push_str(&format!(" · {pending_count} pending"));
            }
            if !app.listing.tools.is_empty() {
                text.push_str(&format!(" · tools: {}", app.listing.tools.join(", ")));
            }
            Line::styled(text, Style::new().add_modifier(Modifier::DIM))
        }
    };

    frame.render_widget(Paragraph::new(vec![top, second]), area);
}

fn source_label(source: Source) -> &'static str {
    match source {
        Source::Agent => "agent",
        Source::Definition => "definition",
        Source::Default => "default",
    }
}

fn format_signed_characters(characters: i64) -> String {
    let prefix = if characters < 0 { "−" } else { "" };
    format!("{prefix}{}", thousands(characters.unsigned_abs()))
}

fn format_signed_tokens(characters: i64) -> String {
    let prefix = if characters < 0 { "−" } else { "" };
    format!(
        "{prefix}~{}",
        thousands(estimate(characters.unsigned_abs()))
    )
}

fn render_toggles(frame: &mut Frame<'_>, area: ratatui::layout::Rect, app: &App) {
    let (title, border_style) = match app.scope {
        Scope::Agent => (" toggles ", Style::default()),
        Scope::Definition => (
            " toggles — shared definition ",
            Style::new().fg(Color::Yellow),
        ),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(border_style);

    let items: Vec<ListItem<'_>> = app
        .listing
        .toggles
        .iter()
        .map(|toggle| {
            let shown_on = toggle
                .pending
                .as_ref()
                .map_or(toggle.on, |pending| pending.on);
            let bullet = if shown_on { "●" } else { "○" };
            let (mark, mark_style) = match &toggle.pending {
                Some(pending) if pending.by != "operator" => (" ✦", Style::new().fg(Color::Yellow)),
                Some(_) => (" *", Style::new().fg(Color::Cyan)),
                None => ("  ", Style::default()),
            };
            let source = source_label(toggle.source);
            let cost = match toggle.cost_characters {
                Some(characters) => format_signed_tokens(characters),
                None => "not meas.".to_owned(),
            };
            ListItem::new(Line::from(vec![
                Span::raw(format!(" {bullet} {:<12}", toggle.name)),
                Span::styled(mark, mark_style),
                Span::styled(
                    format!("  {source:<11}"),
                    Style::new().add_modifier(Modifier::DIM),
                ),
                Span::raw(format!("{cost:>9}")),
            ]))
        })
        .collect();

    let mut state = ListState::default();
    if !app.listing.toggles.is_empty() {
        state.select(Some(app.selected));
    }
    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(list, area, &mut state);
}

fn render_detail(frame: &mut Frame<'_>, area: ratatui::layout::Rect, app: &App) {
    let title = app
        .selected_toggle()
        .map(|toggle| format!(" {} ", toggle.name))
        .unwrap_or_else(|| " details ".to_owned());
    let block = Block::default().borders(Borders::ALL).title(title);

    let mut lines = Vec::new();
    if let Some(toggle) = app.selected_toggle() {
        let now = if toggle.on { "on" } else { "off" };
        let source = source_label(toggle.source);
        let state_line = match &toggle.pending {
            Some(pending) => format!(
                "now {now} ({source}) → pending {} ({})",
                if pending.on { "on" } else { "off" },
                pending.by
            ),
            None => format!("now {now} ({source})"),
        };
        lines.push(Line::styled(
            state_line,
            Style::new().add_modifier(Modifier::BOLD),
        ));
        let cost_line = match toggle.cost_characters {
            Some(characters) => format!(
                "cost: {} chars ({} tokens)",
                format_signed_characters(characters),
                format_signed_tokens(characters),
            ),
            None => "cost: not measured".to_owned(),
        };
        lines.push(Line::from(cost_line));
        lines.push(Line::from(format!("gives: {}", toggle.gives)));
        lines.push(Line::from(format!("when off: {}", toggle.when_off)));
    }
    if let Some(diagnosis) = &app.diagnosis {
        lines.push(Line::from(""));
        lines.push(Line::styled(
            "this session:",
            Style::new().add_modifier(Modifier::BOLD),
        ));
        for line in diagnosis.lines() {
            lines.push(Line::from(line.to_owned()));
        }
    }

    frame.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: true }),
        area,
    );
}

fn render_assistant(frame: &mut Frame<'_>, area: ratatui::layout::Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" tx-assistant ");
    let mut lines = Vec::new();
    if let Some(watch) = &app.assistant {
        lines.push(Line::from(vec![
            Span::styled("you  ", Style::new().fg(Color::Cyan)),
            Span::raw(watch.question.as_str()),
        ]));
        if let Some(error) = &watch.error {
            lines.push(Line::from(vec![
                Span::styled("err  ", Style::new().fg(Color::Red)),
                Span::raw(error.as_str()),
            ]));
        } else if let Some(reply) = &watch.reply {
            let prefix = if watch.busy { "asst… " } else { "asst " };
            lines.push(Line::from(vec![
                Span::styled(prefix, Style::new().fg(Color::Yellow)),
                Span::raw(reply.as_str()),
            ]));
        } else if let Some(activity) = &watch.activity {
            lines.push(Line::from(vec![
                Span::styled("asst ", Style::new().fg(Color::Yellow)),
                Span::styled(activity.as_str(), Style::new().add_modifier(Modifier::DIM)),
            ]));
        }
    } else if !app.input_mode {
        lines.push(Line::styled(
            "press / to ask the tx-assistant about this agent",
            Style::new().add_modifier(Modifier::DIM),
        ));
    }
    if app.input_mode {
        lines.push(Line::from(vec![
            Span::styled("▸ ", Style::new().fg(Color::Cyan)),
            Span::raw(app.input.as_str()),
            Span::styled("_", Style::new().add_modifier(Modifier::BOLD)),
        ]));
    }
    frame.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: true }),
        area,
    );
}

/// Compact summary of [`DiagnoseReport`] for the detail pane.
pub fn format_diagnosis(report: &DiagnoseReport) -> String {
    let Some(summary) = &report.summary else {
        return report
            .note
            .clone()
            .unwrap_or_else(|| "no transcript data".to_owned());
    };
    let mut lines = Vec::new();
    let mut first = format!("{} steps ({} turns)", summary.steps, summary.turns);
    if let Some(largest) = summary.largest_prompt_tokens {
        first.push_str(&format!(" · peak {}", thousands(largest)));
        if let Some(window) = summary.context_window {
            first.push_str(&format!(
                " ({} of {})",
                percent(largest, window),
                thousands(window)
            ));
        }
    }
    lines.push(first);

    let mut second = Vec::new();
    if summary.total_prompt_tokens > 0 {
        second.push(format!(
            "cache {}",
            percent(summary.cache_read_tokens, summary.total_prompt_tokens)
        ));
    }
    if summary.full_cache_misses > 0 {
        let noun = if summary.full_cache_misses == 1 {
            "miss"
        } else {
            "misses"
        };
        second.push(format!("{} full {noun}", summary.full_cache_misses));
    }
    if let Some(longest) = &summary.longest_step {
        second.push(format!(
            "longest {} ({} out)",
            duration(longest.duration_ms),
            thousands(longest.output_tokens)
        ));
    }
    if !second.is_empty() {
        lines.push(second.join(" · "));
    }

    let mut flags = Vec::new();
    if summary.thinking_only_end_steps > 0 {
        flags.push(format!(
            "{} thinking-only end",
            summary.thinking_only_end_steps
        ));
    }
    if summary.compactions > 0 {
        flags.push(format!("{} compactions", summary.compactions));
    }
    if !flags.is_empty() {
        lines.push(format!("signals: {}", flags.join(", ")));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use tx_core::{AgentId, EngineKind};

    use super::*;
    use crate::probe::report::Size;
    use crate::toggles::{CATALOGUE, Pending};

    fn sample_agent() -> Agent {
        Agent {
            id: AgentId::mint(),
            name: "issue-170".to_owned(),
            engine: EngineKind::CLAUDE,
            working_directory: PathBuf::from("/tmp/work"),
            roles: vec!["COMMON".to_owned()],
            definition: None,
            env: Vec::new(),
            state: LlmEngineState::Idle,
            idle_reason: None,
            created_at: 0.0,
            last_modified_at: 0.0,
            last_activity_at: None,
            tags: Vec::new(),
            parent_id: None,
            ext: BTreeMap::new(),
            other: serde_json::Map::new(),
        }
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    #[test]
    fn screen_renders_pending_assistant_mark_costs_and_shared_definition_scope() {
        let listing = Listing {
            target: "issue-170".to_owned(),
            scope: "agent",
            definition: "developer".to_owned(),
            engine: "claude".to_owned(),
            model: Some("opus".to_owned()),
            effort: Some("high".to_owned()),
            tools: vec!["Bash".to_owned(), "Read".to_owned()],
            fixed: Some(Size {
                characters: 37_956,
                tokens_estimate: 9_489,
            }),
            toggles: vec![
                ToggleState {
                    name: CATALOGUE[0].name,
                    on: true,
                    source: Source::Default,
                    pending: Some(Pending {
                        on: false,
                        by: "tx-assistant".to_owned(),
                    }),
                    cost_characters: Some(7_459),
                    gives: CATALOGUE[0].gives,
                    when_off: CATALOGUE[0].when_off,
                },
                ToggleState {
                    name: CATALOGUE[1].name,
                    on: true,
                    source: Source::Default,
                    pending: None,
                    cost_characters: None,
                    gives: CATALOGUE[1].gives,
                    when_off: CATALOGUE[1].when_off,
                },
            ],
        };
        let mut app = App::new(sample_agent(), listing);
        app.diagnosis = Some("70 steps (4 turns) · peak 57,570".to_owned());

        let mut terminal = Terminal::new(TestBackend::new(104, 32)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let agent_view = buffer_text(&terminal);
        assert!(agent_view.contains("issue-170 · claude · opus · effort high · idle"));
        assert!(agent_view.contains("[agent]"));
        assert!(agent_view.contains("subagents"));
        assert!(agent_view.contains('✦'));
        assert!(agent_view.contains("~7,624 tokens after 1 pending"));
        assert!(agent_view.contains("70 steps (4 turns)"));

        app.scope = Scope::Definition;
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let definition_view = buffer_text(&terminal);
        assert!(definition_view.contains("developer · claude · opus · effort high"));
        assert!(!definition_view.contains("issue-170 · claude"));
        assert!(definition_view.contains("shared definition"));
        assert!(definition_view.contains("[definition · shared]"));
    }
}
