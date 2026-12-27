//! tx-core plugin `labels`: what a session is called, seen from tmux. `whoami` and the internal
//! feeds tmux and fzf call (`_pane-info`, `_tmux-name`, `_relabel`, `_pane-label`,
//! `_label-program`), plus the
//! `keys/labels.tmux` fragment: prefix+S session tree, pane-border labels.

use std::sync::Arc;

use tx_core::{
    Agent, AgentId, CoreError, ListFilter, LlmEngineState, Plugin, PluginError, Registry, TxCore,
    Verb, VerbError, VerbIo, events,
};

use tx_client::render::{PickerEntry, activity_at, reltime};
use tx_client::theme::{Role, active};
use tx_client::tmux::{BADGE_OPTION, SHOWS_OPTION, Ui};
use tx_client::views::{REMOTE_AGENT_OPTION, REMOTE_HOST_OPTION, REMOTE_STATE_OPTION};

pub const PLUGIN_ID: &str = "labels";

const NAME_OPTION: &str = "@tx-name";
const REMOTE_OPTION: &str = "@remote-session";
/// The session options of a remote proxy, in the order [`remote_proxy_label`] takes their values.
const PROXY_OPTIONS: [&str; 3] = [REMOTE_HOST_OPTION, REMOTE_AGENT_OPTION, REMOTE_STATE_OPTION];

#[derive(Clone, Copy, Debug, Default)]
pub struct LabelsPlugin;

impl Plugin for LabelsPlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, r: &mut Registry) -> Result<(), PluginError> {
        r.verb(Arc::new(PaneInfo));
        r.verb(Arc::new(TmuxName));
        r.verb(Arc::new(Relabel));
        r.verb(Arc::new(Whoami));
        r.verb(Arc::new(PaneLabel));
        r.verb(Arc::new(LabelProgram));
        Ok(())
    }
}

fn write_out(io: &mut VerbIo<'_>, text: &str) -> Result<(), VerbError> {
    io.stdout
        .write_all(text.as_bytes())
        .map_err(|e| VerbError::Failed(format!("write: {e}")))
}

/// `None` when nothing has that name or id.
fn resolve_or_not_found(core: &TxCore, token: &str) -> Result<Option<AgentId>, VerbError> {
    match core.resolve(token) {
        Ok(id) => Ok(Some(id)),
        Err(CoreError::NotFound(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub struct PaneInfo;

impl Verb for PaneInfo {
    fn name(&self) -> &'static str {
        "_pane-info"
    }

    fn usage(&self) -> &'static str {
        "_pane-info <session_id>   name and tags, two lines (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let text = argv
            .first()
            .and_then(|raw| raw.parse::<AgentId>().ok())
            .and_then(|id| core.get_agent(&id).ok())
            .map_or_else(
                || "\n\n".to_owned(),
                |session| format!("{}\n{}\n", session.name, session.tags.join(",")),
            );
        write_out(io, &text)?;
        Ok(0)
    }
}

pub struct TmuxName;

impl Verb for TmuxName {
    fn name(&self) -> &'static str {
        "_tmux-name"
    }

    fn usage(&self) -> &'static str {
        "_tmux-name <name>   the live tmux target, if any (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let Some(token) = argv.first() else {
            let _ = writeln!(io.stderr, "usage: tx _tmux-name <name>");
            return Ok(2);
        };
        let Some(id) = resolve_or_not_found(core, token)? else {
            return Ok(0);
        };
        let session = core.get_agent(&id)?;
        if let Some(target) = Ui::from_core(core).live_targets().get(&session.name) {
            write_out(io, &format!("{target}\n"))?;
        }
        Ok(0)
    }
}

pub struct Relabel;

impl Verb for Relabel {
    fn name(&self) -> &'static str {
        "_relabel"
    }

    fn usage(&self) -> &'static str {
        "_relabel   refresh every session's @tx-name (internal)"
    }

    fn run(&self, core: &TxCore, _io: &mut VerbIo<'_>, _argv: &[String]) -> Result<i32, VerbError> {
        let ui = Ui::from_core(core);
        let live = ui.live_targets();
        let sessions = core.list_agents_full(&ListFilter::new().running())?;
        for session in sessions {
            if !live.contains_key(&session.name) {
                continue;
            }
            let label = if session.tags.is_empty() {
                session.name.clone()
            } else {
                format!("{} [{}]", session.name, session.tags.join(","))
            };
            let _ = ui.set_session_option(&session.name, NAME_OPTION, &label);
        }
        Ok(0)
    }
}

pub struct Whoami;

impl Verb for Whoami {
    fn name(&self) -> &'static str {
        "whoami"
    }

    fn usage(&self) -> &'static str {
        "whoami   the session this terminal runs in"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, _argv: &[String]) -> Result<i32, VerbError> {
        let ui = Ui::from_core(core);
        if !ui.inside() {
            let _ = writeln!(io.stderr, "tx whoami: not inside the tx tmux server");
            return Ok(1);
        }
        let raw = ui
            .current_session_name()
            .ok_or_else(|| VerbError::Failed("could not read the tmux session name".into()))?;
        let name = match resolve_or_not_found(core, &raw)? {
            Some(id) => core.get_agent(&id)?.name,
            None => raw,
        };
        write_out(io, &format!("{name}\n"))?;
        Ok(0)
    }
}

pub struct PaneLabel;

impl Verb for PaneLabel {
    fn name(&self) -> &'static str {
        "_pane-label"
    }

    fn usage(&self) -> &'static str {
        "_pane-label <pane_id> [rev]   pane-border label (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let Some(pane) = argv.first().filter(|pane| !pane.is_empty()) else {
            return Ok(0);
        };
        let ui = Ui::from_core(core);
        let theme = active();
        let snapshot = ui.pane_label_snapshot(pane, REMOTE_OPTION);
        let pane_badge = snapshot.badge;
        let label = if let Some(remote) = snapshot.remote {
            format!("(r) {remote}")
        } else if let Some((inner_name, tx_id)) = snapshot.inner {
            nested_label(
                core,
                &ui,
                theme,
                &inner_name,
                tx_id.as_deref(),
                pane_badge.as_deref(),
            )
        } else if let Some(chips) = badge_chips(pane_badge.as_deref(), None) {
            format!(
                "#[{}]waiting#[default] #[align=right]{chips}",
                theme.tmux_fg_style(Role::Muted),
            )
        } else {
            format!(
                "#[{}]{}#[default]",
                theme.tmux_fg_style(Role::Muted),
                theme.glyphs.empty
            )
        };
        write_out(io, &label)?;
        Ok(0)
    }
}

/// The program the border label runs: the plugin's own when it is installed as a bundle (tmux
/// then starts it directly, not through `tx`), `tx` when it is compiled in. The key fragment asks
/// once, when the server's configuration loads.
pub struct LabelProgram;

impl Verb for LabelProgram {
    fn name(&self) -> &'static str {
        "_label-program"
    }

    fn usage(&self) -> &'static str {
        "_label-program   the program the pane-border label runs (internal)"
    }

    fn run(&self, _core: &TxCore, io: &mut VerbIo<'_>, _argv: &[String]) -> Result<i32, VerbError> {
        let program = std::env::current_exe()
            .map_err(|error| VerbError::Failed(format!("current_exe: {error}")))?;
        write_out(io, &format!("{}\n", program.display()))?;
        Ok(0)
    }
}

/// Parses comma-separated `@tx-badge` values from pane and/or session options, deduplicates in
/// order, and renders each as an accented pill chip.
fn badge_chips(pane_badges: Option<&str>, session_badges: Option<&str>) -> Option<String> {
    let mut items: Vec<&str> = Vec::new();
    for raw in [pane_badges, session_badges].into_iter().flatten() {
        for part in raw.split(',').map(str::trim).filter(|part| !part.is_empty()) {
            if !items.contains(&part) {
                items.push(part);
            }
        }
    }
    if items.is_empty() {
        return None;
    }
    Some(
        items
            .into_iter()
            .map(|text| format!("#[#{{@tx-chip-style}}] {text} #[default]"))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// A pane's header: the agent's state, its name, how long it has been in that state, its tags.
/// The state leads, so it is found at the left of a header however wide the pane is. The raw
/// tmux name when the session has no record.
fn nested_label(
    core: &TxCore,
    ui: &Ui,
    theme: &tx_client::theme::Theme,
    inner: &str,
    tx_id: Option<&str>,
    pane_badge: Option<&str>,
) -> String {
    let [host, agent, state] = PROXY_OPTIONS;
    let [session_badge, shown, proxy @ ..] =
        ui.session_options(inner, [BADGE_OPTION, SHOWS_OPTION, host, agent, state]);
    let chips = badge_chips(pane_badge, session_badge.as_deref());
    let session = tx_id
        .and_then(|id| id.parse::<AgentId>().ok())
        .and_then(|id| core.get_agent(&id).ok())
        .or_else(|| core.resolve(inner).and_then(|id| core.get_agent(&id)).ok())
        .or_else(|| {
            shown
                .as_deref()
                .and_then(|target| core.resolve(target).and_then(|id| core.get_agent(&id)).ok())
        });
    let body = match session {
        Some(session) => {
            let mut label = format!(
                "{}#[#{{?pane_active,bold,nobold}}]{}#[default]{}",
                state_mark(&session, theme),
                session.name,
                state_age(&session, events::now())
            );
            for tag in &session.tags {
                label.push_str(&format!("  #[fg={}]{tag}#[default]", theme.tag_tmux(tag)));
            }
            label
        }
        None => {
            if let Some(remote_label) = remote_proxy_label(core, theme, proxy).or_else(|| {
                shown.as_deref().and_then(|target| {
                    remote_proxy_label(core, theme, ui.session_options(target, PROXY_OPTIONS))
                })
            }) {
                remote_label
            } else if let Some(shown) = shown.as_deref() {
                format!("#[#{{?pane_active,bold,nobold}}]{shown}#[default]")
            } else if chips.is_some() {
                format!("#[{}]waiting#[default]", theme.tmux_fg_style(Role::Muted))
            } else {
                format!("#[#{{?pane_active,bold,nobold}}]{inner}#[default]")
            }
        }
    };
    match chips {
        Some(chips) => format!("{body} #[align=right]{chips}"),
        None => body,
    }
}

/// Pane header for a local tmux proxy session showing a remote agent: live remote agent state,
/// bare name, real tags, and plain host label when connected and cached.
fn remote_proxy_label(
    core: &TxCore,
    theme: &tx_client::theme::Theme,
    [host, agent, state]: [Option<String>; 3],
) -> Option<String> {
    let host = host?;
    let agent = agent?;
    let state = state.unwrap_or_else(|| "connecting".to_owned());
    let target = format!("{host}:{agent}");
    if state == "connected"
        && let Some(cached) = tx_client::remote::cached_agents(core)
            .into_iter()
            .find(|entry| entry.target == target)
    {
        let mut label = format!(
            "{}#[#{{?pane_active,bold,nobold}}]{agent}#[default]{}",
            state_mark(&cached.agent, theme),
            state_age(&cached.agent, events::now())
        );
        for tag in &cached.agent.tags {
            label.push_str(&format!("  #[fg={}]{tag}#[default]", theme.tag_tmux(tag)));
        }
        label.push_str(&format!(
            "  #[{}]{host}#[default]",
            theme.tmux_fg_style(Role::Muted)
        ));
        return Some(label);
    }
    let glyphs = theme.glyphs;
    let (glyph, role, status_suffix) = match state.as_str() {
        "connected" => (glyphs.working, Role::Working, ""),
        "connecting" => (glyphs.starting, Role::Muted, "  connecting"),
        "ended" => (glyphs.idle, Role::Muted, "  ended"),
        _ => (glyphs.needs_you, Role::Signal, "  disconnected"),
    };
    let mut label = format!(
        "#[{}]{glyph}#[default] #[#{{?pane_active,bold,nobold}}]{agent}#[default]",
        theme.tmux_fg_style(role)
    );
    if !status_suffix.is_empty() {
        label.push_str(&format!(
            "#[{}]{status_suffix}#[default]",
            theme.tmux_fg_style(role)
        ));
    }
    label.push_str(&format!(
        "  #[{}]{host}#[default]",
        theme.tmux_fg_style(Role::Muted)
    ));
    Some(label)
}

/// The state's glyph and a space: green while the agent works, signal when waiting on the
/// operator, info while waiting on background shells or subagents, muted otherwise; nothing when
/// ended.
fn state_mark(session: &Agent, theme: &tx_client::theme::Theme) -> String {
    let glyphs = theme.glyphs;
    let (glyph, role) = match session.state {
        LlmEngineState::Working => (glyphs.working, Role::Working),
        LlmEngineState::Waiting if session.needs_operator() => (glyphs.needs_you, Role::Signal),
        LlmEngineState::Waiting => (glyphs.waiting, Role::Info),
        LlmEngineState::Starting => (glyphs.starting, Role::Muted),
        LlmEngineState::Idle => (glyphs.idle, Role::Muted),
        LlmEngineState::Ended => return String::new(),
    };
    format!("#[{}]{glyph}#[default] ", theme.tmux_fg_style(role))
}

/// The state detail after the agent name: `needs you <age>` when waiting on the operator,
/// `waiting` (plus background task breakdown) while waiting on shells/subagents, age since last
/// activity while idle; nothing while working, starting or ended.
fn state_age(session: &Agent, now: f64) -> String {
    let theme = active();
    if session.needs_operator() {
        let since = activity_at(PickerEntry::Agent(session));
        let age = if now - since < 60.0 {
            "0m".to_owned()
        } else {
            reltime(Some(since), now)
        };
        let detail = match session.waiting_on.and_then(tx_core::WaitingOn::task_summary) {
            Some(tasks) => format!("needs you {age}, {tasks}"),
            None => format!("needs you {age}"),
        };
        return format!("  #[{}]{detail}#[default]", theme.tmux_fg_style(Role::Signal));
    }
    if session.state == LlmEngineState::Waiting {
        let label = tx_core::state_display(session.state, session.waiting_on);
        return format!("  #[{}]{label}#[default]", theme.tmux_fg_style(Role::Info));
    }
    if session.state != LlmEngineState::Idle {
        return String::new();
    }
    let since = activity_at(PickerEntry::Agent(session));
    let age = if now - since < 60.0 {
        "0m".to_owned()
    } else {
        reltime(Some(since), now)
    };
    format!("  #[{}]{age}#[default]", theme.tmux_fg_style(Role::Muted))
}
