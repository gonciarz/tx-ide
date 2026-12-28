//! The terminal and the event loop: raw mode + alternate screen + mouse capture (restored on
//! exit and on panic), keys / mouse / resize multiplexed with the refresh tick.
//!
//! `C` opens the settings panel; its changes are saved to `config.yaml` here ([`Store`]), and a
//! hand edit of the file (the panel's `e`, or any editor) is picked up on the refresh tick. A
//! change that can't be saved (a read-only config) is reported with the YAML to add by hand.
//!
//! f, a and p show the cursor lane's session through tx-client ([`Ui::show_session`]):
//! f focuses the pane already showing it (with none, the timeline stays and says so), a lets the
//! operator pick a pane to attach it into (attach-to), p nest-attaches it in a full-screen popup.
//! Enter focuses the linked `timeline-peek` pane (or says there is none). Viewed in a pane, the
//! loop does it itself. The resident viewed through the popup cannot reach the outer client, so it leaves `<mode> <name>`
//! in [`GOTO_OPTION`] on its own tmux session and detaches; `tx _timeline-attach`, which runs
//! on the outer client, picks it up. Every tmux call goes through `tx-client` against the core's
//! own server.

use std::io::{self, Read};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::crossterm::execute;

use tx_client::message::{Messenger, ask_assistant, deliver_as_operator};
use tx_client::settings::{Store, Values};
use tx_client::show::Show;
use tx_client::tmux::Ui;
use tx_core::{CoreError, TxCore};

use super::app::{App, OutgoingMessage};
use super::focus::{self, FocusEntry, FocusPublisher};
use super::identity::IdentityStore;
use super::model::{Builder, Payload, load_sessions, transcripts};
use super::regroup::Mover;
use super::settings::{Settings, declarations};
use super::{PLUGIN_ID, ui};

/// How often the store and transcripts are re-read while idle.
pub const TICK: Duration = Duration::from_secs(3);
/// How often the event loop stats `<cache>/remotes/*.json` so pushed remote state updates render
/// within ~200 ms instead of waiting for [`TICK`].
const REMOTE_CACHE_POLL: Duration = Duration::from_millis(200);
/// Terminals report several wheel events per physical notch: Ctrl+wheel zoom steps at most
/// once per this interval.
pub const WHEEL_ZOOM_INTERVAL: Duration = Duration::from_millis(150);
/// Session option on the resident's tmux session: `<mode> <session name>` a pick asked for.
pub const GOTO_OPTION: &str = "@tx_timeline_goto";
/// Session options on the resident's tmux session: the outer client and pane `_timeline-attach`
/// attached from, so an in-place artifacts overlay targets the terminal that opened `prefix+T`.
pub const CLIENT_OPTION: &str = "@tx_timeline_client";
pub const PANE_OPTION: &str = "@tx_timeline_pane";
/// The popup's nested attach on `session` that pressed the key lets go; another screen's stays.
pub fn detach_session(tmux: &Ui, session: &str) -> io::Result<()> {
    tmux.detach_latest_client(session).map_err(io::Error::other)
}

/// A payload over this host's own local records (used by `_timeline-json` so remote caches are
/// never re-exported across hosts).
pub fn local_payload(
    core: &TxCore,
    builder: &mut Builder,
    days: f64,
    now: f64,
) -> io::Result<Payload> {
    let sessions = load_sessions(core).map_err(|error: CoreError| io::Error::other(error))?;
    let transcripts = transcripts(core, &sessions);
    Ok(builder.build(&sessions, &transcripts, days, now))
}

/// A payload over the current records plus any cached remote host timelines.
pub fn payload(core: &TxCore, builder: &mut Builder, days: f64, now: f64) -> io::Result<Payload> {
    let mut built = local_payload(core, builder, days, now)?;
    tx_client::remote::trigger_refresh(core);
    let cached = tx_client::remote::cached_agents(core);
    let waiting_targets: std::collections::HashSet<String> = cached
        .iter()
        .filter(|entry| entry.agent.needs_operator())
        .map(|entry| entry.target.clone())
        .collect();
    let remote_waiting_on: std::collections::HashMap<String, tx_core::WaitingOn> = cached
        .iter()
        .filter_map(|entry| {
            (entry.agent.state == tx_core::LlmEngineState::Waiting)
                .then_some(entry.agent.waiting_on)
                .flatten()
                .map(|waiting_on| (entry.target.clone(), waiting_on))
        })
        .collect();
    let remote_tags: std::collections::HashMap<String, Vec<String>> = cached
        .iter()
        .filter(|entry| !entry.agent.tags.is_empty())
        .map(|entry| (entry.target.clone(), entry.agent.tags.clone()))
        .collect();
    for (host_name, _remote_tag, raw) in tx_client::remote::cached_timelines(core) {
        built.merge_remote_json(
            &host_name,
            &raw,
            &waiting_targets,
            &remote_waiting_on,
            &remote_tags,
        );
    }
    built.apply_live_remote_states(&cached, now);
    let saved_order = super::model::load_group_order(&core.config().plugin_data_dir(PLUGIN_ID));
    built
        .groups
        .sort_by_key(|group| super::model::saved_position(&saved_order, &group.key));
    let attached = Ui::from_core(core).attached_sessions();
    for lane in &mut built.lanes {
        let target = lane.target();
        lane.attached = lane.live
            && lane.state != "ended"
            && tx_client::tmux::is_attached(&target, &attached);
    }
    Ok(built)
}

/// The minimum `days` of history the payload needs for a window of `window` minutes.
fn days_for(days: f64, window: f64) -> f64 {
    days.max(window / 1440.0)
}

/// The timeline's block of `config.yaml`.
pub fn store(core: &TxCore) -> io::Result<Store> {
    Store::open(core, PLUGIN_ID).map_err(io::Error::other)
}

/// The window `saved` and the flags (`run`) ask for, so the first payload reaches back far
/// enough; a bad value falls back to the default here and is reported by the app.
pub fn initial_window(saved: &Values, run: &Values) -> f64 {
    let mut values = saved.clone();
    values.extend(run.clone());
    Settings::parse(&declarations(), &values)
        .unwrap_or_else(|_| Settings::defaults())
        .window
}

/// `run` holds the values the flags give for this run. `resident` is the tmux session name of
/// a popup-hosted timeline: q and Enter detach it instead of quitting. `focus_key` names the
/// shared tmux focus channel (`None` / `"default"` -> `@tx-timeline-focus`).
pub fn run(
    core: &TxCore,
    mut builder: Builder,
    days: f64,
    run: Values,
    resident: Option<&str>,
    focus_key: Option<&str>,
) -> io::Result<()> {
    let tmux = Ui::from_core(core);
    let mut store = store(core)?;
    let saved = store.saved().clone();
    let now = tx_core::events::now();
    let first = days_for(days, initial_window(&saved, &run));
    let mut app = App::new(payload(core, &mut builder, first, now)?, now, saved, run);
    app.load_identity(IdentityStore::load(
        &core.config().plugin_data_dir(PLUGIN_ID),
        focus_key,
    ));
    app.messenger = Messenger::from_core(core);
    app.assistant_available = core.verb("assistant").is_some();
    let mut terminal = ratatui::try_init()?;
    execute!(io::stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    let result = event_loop(
        &mut terminal,
        &mut app,
        Context {
            core,
            builder: &mut builder,
            days,
            tmux: &tmux,
            store: &mut store,
            resident,
            focus_key,
        },
    );
    let _ = execute!(io::stdout(), DisableBracketedPaste, DisableMouseCapture);
    ratatui::restore();
    result
}

struct Context<'a> {
    core: &'a TxCore,
    builder: &'a mut Builder,
    days: f64,
    tmux: &'a Ui,
    store: &'a mut Store,
    resident: Option<&'a str>,
    focus_key: Option<&'a str>,
}

/// Enqueues the cursor lane on the background focus publisher without blocking the UI thread.
/// `operator`: a key or the mouse asked, which takes the channel over from any other timeline.
fn publish_cursor(app: &App, publisher: &FocusPublisher, operator: bool) {
    let Some(lane) = app.cursor_lane() else {
        return;
    };
    publisher.send(FocusEntry::from_lane(lane), operator);
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    context: Context<'_>,
) -> io::Result<()> {
    let Context {
        core,
        builder,
        days,
        tmux,
        store,
        resident,
        focus_key,
    } = context;
    terminal.draw(|frame| ui::render(app, frame))?;
    app.fit_initial();
    let publisher = FocusPublisher::spawn(tmux.clone(), focus_key.map(str::to_owned));
    // The resident starts because its popup is opening.
    let shown = resident.is_some()
        || tmux
            .current_session_name()
            .is_some_and(|session| tmux.session_attached(&session));
    publish_cursor(app, &publisher, shown);
    let mut next_tick = Instant::now() + TICK;
    let mut last_wheel_zoom: Option<Instant> = None;
    let mut pending_event: Option<Event> = None;
    let mut last_remote_fingerprint = tx_client::remote::cache_fingerprint(core);
    let mut mover = Mover::default();
    let mut dirty = true;
    while !app.quit {
        if dirty {
            terminal.draw(|frame| ui::render(app, frame))?;
            dirty = false;
        }
        let first_event = match pending_event.take() {
            Some(event) => Some(event),
            None => {
                let remaining = next_tick.saturating_duration_since(Instant::now());
                let mut wait = if tx_client::remote::available(core) {
                    remaining.min(REMOTE_CACHE_POLL)
                } else {
                    remaining
                };
                if let Some(message_wait) = app.message_timeout() {
                    wait = wait.min(message_wait);
                }
                if event::poll(wait)? {
                    Some(event::read()?)
                } else {
                    None
                }
            }
        };
        if let Some(event) = first_event {
            let mut operator = is_input(&event);
            dispatch(app, terminal, event, &mut last_wheel_zoom)?;
            // drain what arrived in the same burst (wheel notches, drag moves), but only up to a
            // move to another group or a confirmed stop: what follows acts on its outcome
            while app.regroup.is_none() && app.stop_lane.is_none() && event::poll(Duration::ZERO)? {
                let event = event::read()?;
                operator |= is_input(&event);
                dispatch(app, terminal, event, &mut last_wheel_zoom)?;
            }
            publish_cursor(app, &publisher, operator);
            dirty = true;
        }
        app.poll_message_submit();
        if let Some(message) = app.send_message.take() {
            match message {
                OutgoingMessage::Agent { sid, name, text } => {
                    match deliver_as_operator(core, &sid, &name, &text) {
                        Ok(confirmation) => app.status = Some(confirmation),
                        Err(error) => app.notice = Some(error),
                    }
                }
                OutgoingMessage::Assistant {
                    selected_session,
                    text,
                } => {
                    app.status = Some("→ tx-assistant: sending…".to_owned());
                    terminal.draw(|frame| ui::render(app, frame))?;
                    match ask_assistant(core, selected_session.as_deref(), &text) {
                        Ok(confirmation) => app.status = Some(confirmation),
                        Err(error) => {
                            app.status = None;
                            app.notice = Some(error);
                        }
                    }
                }
            }
            dirty = true;
        }
        if let Some(regroup) = app.regroup.take() {
            match mover.write(core, &regroup) {
                Ok(()) => {
                    app.regrouped(&regroup);
                    next_tick = Instant::now();
                }
                Err(error) => app.notice = Some(error),
            }
            dirty = true;
        }
        if app.identity_dirty {
            app.identity_dirty = false;
            if let Err(error) = app
                .identity
                .save(&core.config().plugin_data_dir(PLUGIN_ID), focus_key)
            {
                app.notice = Some(format!("save identity: {error}"));
            }
            dirty = true;
        }
        if let Some((key, value)) = app.save.take() {
            let outcome = match &value {
                Some(value) => store.save(key, value),
                None => store.remove(key),
            };
            match (outcome, value) {
                (Ok(()), Some(value)) => app.saved_setting(key, value),
                (Ok(()), None) => app.reset_setting(key),
                (Err(error), value) => {
                    app.report(vec![error.to_string(), store.by_hand(key, value.as_ref())])
                }
            }
        }
        if app.edit_config {
            app.edit_config = false;
            // a fresh install has no config directory, and an editor would fail to save
            match store.create_directory() {
                Ok(()) => {
                    edit_config(terminal, store.path())?;
                    reload(app, store);
                }
                Err(error) => app.report(vec![error.to_string()]),
            }
        }
        if let Some(pick) = app.goto.take() {
            jump(app, pick, core, tmux, resident);
        }
        if app.goto_peek {
            app.goto_peek = false;
            focus_peek(app, core, tmux, resident, focus_key);
        }
        if let Some(index) = app.artifacts.take() {
            open_artifacts(app, index, core, tmux, resident, terminal)?;
        }
        if let Some(request) = app.stop_lane.take() {
            if request.remote {
                app.status = Some(format!("Stopping \"{}\"…", request.display_name));
                terminal.draw(|frame| ui::render(app, frame))?;
            }
            match tx_client::stop::stop_session(core, tmux, &request.token) {
                Ok(stopped) => {
                    app.status = Some(format!("Stopped \"{}\"", stopped.display_name));
                    next_tick = Instant::now();
                }
                Err(error) => {
                    app.status = None;
                    app.notice = Some(error.to_string());
                }
            }
            dirty = true;
        }
        let tick_due = Instant::now() >= next_tick;
        let current_remote_fingerprint = tx_client::remote::cache_fingerprint(core);
        if tick_due || current_remote_fingerprint != last_remote_fingerprint {
            if tick_due {
                reload(app, store);
            }
            let now = tx_core::events::now();
            // A store hiccup keeps the last frame; the next tick retries.
            if let Ok(payload) = payload(core, builder, days_for(days, app.window()), now) {
                app.refresh(payload, now);
                publish_cursor(app, &publisher, false);
                dirty = true;
            }
            last_remote_fingerprint = tx_client::remote::cache_fingerprint(core);
            if tick_due {
                next_tick = Instant::now() + TICK;
            }
        }
        if app.quit
            && let Some(session) = resident
        {
            detach_session(tmux, session)?;
            app.quit = false;
            pending_event = wait_while_detached(tmux, session)?;
            publish_cursor(app, &publisher, true);
            next_tick = Instant::now();
            dirty = true;
        }
    }
    Ok(())
}

/// Parks a detached resident timeline with zero redraws or transcript scans until re-attached.
/// Returns the waking key/mouse event so the first input on re-attach is never dropped.
fn wait_while_detached(tmux: &Ui, session: &str) -> io::Result<Option<Event>> {
    const CHECK_INTERVAL: Duration = Duration::from_millis(1_500);
    while !tmux.session_attached(session) {
        if event::poll(CHECK_INTERVAL)? {
            match event::read()? {
                Event::FocusGained | Event::Resize(..) => return Ok(None),
                event @ (Event::Key(_) | Event::Mouse(_)) => return Ok(Some(event)),
                _ => {}
            }
        }
    }
    Ok(None)
}

/// Pick up a change to `config.yaml` made outside the panel.
fn reload(app: &mut App, store: &mut Store) {
    match store.reload() {
        Ok(changed) if changed.is_empty() => {}
        Ok(changed) => app.reloaded(store.saved().clone(), &changed),
        Err(error) => app.report(vec![error.to_string()]),
    }
}

/// Hand the terminal to `$VISUAL` / `$EDITOR` (else nvim) on the config file, then take it back.
fn edit_config(terminal: &mut ratatui::DefaultTerminal, path: &std::path::Path) -> io::Result<()> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "nvim".to_owned());
    execute!(io::stdout(), DisableBracketedPaste, DisableMouseCapture)?;
    ratatui::restore();
    // through the shell, so an editor given with its flags (`code -w`) runs as written
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("sh")
        .arg(path)
        .status();
    *terminal = ratatui::try_init()?;
    execute!(io::stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    terminal.clear()?;
    status.map(drop)
}

/// Where the operator pressed the key.
struct Viewer<'a> {
    client: String,
    pane: Option<String>,
    /// The resident's session when it is viewed through prefix+T's popup: `_timeline-attach`
    /// waits there to show a pick once the popup lets go. A resident attached into a pane, or on
    /// a whole terminal, has nobody waiting, so the pick is shown from here.
    popup: Option<&'a str>,
}

fn viewer<'a>(tmux: &Ui, resident: Option<&'a str>) -> Result<Viewer<'a>, String> {
    let outside = || "not inside tmux".to_owned();
    let Some(session) = resident else {
        return Ok(Viewer {
            client: tmux
                .display_message("#{client_name}", None)
                .ok_or_else(outside)?,
            pane: tmux.current_pane_id(),
            popup: None,
        });
    };
    let client = tmux
        .client_for_pane(&format!("={session}:"))
        .ok_or_else(outside)?;
    let hosting_pane = tmux
        .resolve_outer_client(&client)
        .and_then(|outer| outer.hosting_pane);
    if hosting_pane.is_none()
        && let Some(covered) = tmux.session_option(session, CLIENT_OPTION)
    {
        return Ok(Viewer {
            client: covered,
            pane: tmux.session_option(session, PANE_OPTION),
            popup: Some(session),
        });
    }
    Ok(Viewer {
        client,
        pane: hosting_pane,
        popup: None,
    })
}

/// A pick on lane `index`: show its session that way, or tell the user why not. A focus on a
/// session no pane shows is declined here, with the timeline still open.
fn jump(
    app: &mut App,
    (show, index): (Show, usize),
    core: &TxCore,
    tmux: &Ui,
    resident: Option<&str>,
) {
    let lane = &app.payload.lanes[index];
    let target = lane.target();
    let outcome = if !lane.live {
        Err("not running".to_owned())
    } else {
        show_from(core, tmux, resident, show, &target).map_err(|reason| match show {
            Show::Focus => format!("{reason} (a attach, p popup)"),
            _ => reason,
        })
    };
    if let Err(reason) = outcome {
        app.notice = Some(format!("{target}: {reason}"));
    }
}

/// Focuses the linked `timeline-peek[-<key>]` pane, or tells the user why not.
fn focus_peek(
    app: &mut App,
    core: &TxCore,
    tmux: &Ui,
    resident: Option<&str>,
    focus_key: Option<&str>,
) {
    let peek_session = focus::peek_session_name(focus_key);
    if let Err(reason) = show_from(core, tmux, resident, Show::Focus, &peek_session) {
        let key = focus::normalize_key(focus_key)
            .map(|key| format!(" --key {key}"))
            .unwrap_or_default();
        app.notice = Some(format!(
            "{peek_session}: {reason} (tx timeline peek{key} --open shows it)"
        ));
    }
}

/// Shows session `name` from where the timeline is viewed. A popup lets go first, unless a focus
/// has no pane to go to.
fn show_from(
    core: &TxCore,
    tmux: &Ui,
    resident: Option<&str>,
    show: Show,
    name: &str,
) -> Result<(), String> {
    let viewer = viewer(tmux, resident)?;
    if show == Show::Focus {
        tmux.check_focus(&viewer.client, name)?;
    }
    if let Some(session) = viewer.popup {
        tmux.set_session_option(session, GOTO_OPTION, &format!("{} {name}", show.name()))
            .map_err(|error| error.to_string())?;
        return detach_session(tmux, session).map_err(|error| error.to_string());
    }
    let session = if tx_client::remote::split_target(name).is_some() {
        tx_client::remote::ensure_proxy(core, tmux, name)?
    } else {
        name.to_owned()
    };
    tmux.show_session(&viewer.client, show, &session, viewer.pane.as_deref())
}

/// Opens the highlighted lane's artifact list as a centered modal over the timeline (works for
/// ended lanes too via `lane.sid`). Esc/q returns straight back to the timeline; picking a row
/// detaches a resident popup so `_artifact-go` acts cleanly on the outer terminal.
fn open_artifacts(
    app: &mut App,
    index: usize,
    core: &TxCore,
    tmux: &Ui,
    resident: Option<&str>,
    terminal: &mut ratatui::DefaultTerminal,
) -> io::Result<()> {
    let lane = &app.payload.lanes[index];
    let Viewer {
        client,
        pane,
        popup,
    } = match viewer(tmux, resident) {
        Ok(viewer) => viewer,
        Err(reason) => {
            app.notice = Some(format!("{}: {reason}", lane.name));
            return Ok(());
        }
    };
    execute!(io::stdout(), DisableBracketedPaste, DisableMouseCapture)?;
    let mut command = Command::new(tx_core::sdk::tx_bin());
    command
        .args(core.config().cli_arguments())
        .args(["ui", "artifacts", &lane.sid, "--overlay"])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped());
    if popup.is_some() {
        command.arg("--after-popup");
    }
    command.args(["--client", &client]);
    if let Some(pane) = pane.as_deref() {
        command.args(["--pane", pane]);
    }
    let outcome = match command.spawn() {
        Ok(mut child) => {
            let mut stderr = Vec::new();
            if let Some(mut err) = child.stderr.take() {
                let _ = err.read_to_end(&mut stderr);
            }
            match child.wait() {
                Ok(status) => match status.code() {
                    Some(0) => Ok(true),
                    Some(3) => Ok(false),
                    _ => Err(String::from_utf8_lossy(&stderr)
                        .lines()
                        .rfind(|line| !line.trim().is_empty())
                        .unwrap_or("failed")
                        .to_owned()),
                },
                Err(error) => Err(error.to_string()),
            }
        }
        Err(error) => Err(error.to_string()),
    };
    let _ = execute!(io::stdout(), EnableMouseCapture, EnableBracketedPaste);
    terminal.clear()?;
    match outcome {
        Ok(true) => {
            if let Some(session) = popup {
                detach_session(tmux, session)?;
            }
        }
        Ok(false) => {}
        Err(reason) => app.notice = Some(format!("{}: {reason}", lane.name)),
    }
    Ok(())
}

/// The operator's own doing, unlike a resize.
fn is_input(event: &Event) -> bool {
    matches!(event, Event::Key(_) | Event::Mouse(_))
}

fn is_wheel_zoom(mouse: &ratatui::crossterm::event::MouseEvent) -> bool {
    matches!(
        mouse.kind,
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
    ) && mouse.modifiers.contains(KeyModifiers::CONTROL)
}

fn dispatch(
    app: &mut App,
    terminal: &mut ratatui::DefaultTerminal,
    event: Event,
    last_wheel_zoom: &mut Option<Instant>,
) -> io::Result<()> {
    match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => app.handle_key(key),
        Event::Paste(text) => app.handle_paste(&text),
        Event::Mouse(mouse) if is_wheel_zoom(&mouse) => {
            let now = Instant::now();
            let throttled =
                last_wheel_zoom.is_some_and(|last| now.duration_since(last) < WHEEL_ZOOM_INTERVAL);
            if !throttled {
                *last_wheel_zoom = Some(now);
                app.handle_mouse(mouse);
            }
        }
        Event::Mouse(mouse) => app.handle_mouse(mouse),
        Event::Resize(_, _) => {
            // the geometry is only known after a draw; re-glue to now with the new width
            terminal.draw(|frame| ui::render(app, frame))?;
            app.resized();
        }
        _ => {}
    }
    Ok(())
}

/// One frame at `columns` × `rows`, as plain text: no terminal needed.
pub fn snapshot(
    payload: Payload,
    now: f64,
    saved: Values,
    run: Values,
    columns: u16,
    rows: u16,
) -> String {
    snapshot_with_identity(payload, now, saved, run, IdentityStore::default(), columns, rows)
}

/// One frame at `columns` × `rows` with a preloaded per-`focus_key` [`IdentityStore`].
pub fn snapshot_with_identity(
    payload: Payload,
    now: f64,
    saved: Values,
    run: Values,
    identity: IdentityStore,
    columns: u16,
    rows: u16,
) -> String {
    let mut app = App::new(payload, now, saved, run);
    app.load_identity(identity);
    let mut terminal = Terminal::new(TestBackend::new(columns, rows)).expect("test backend");
    terminal
        .draw(|frame| ui::render(&mut app, frame))
        .expect("test backend");
    app.fit_initial();
    terminal
        .draw(|frame| ui::render(&mut app, frame))
        .expect("test backend");
    ui::buffer_text(terminal.backend().buffer())
}
