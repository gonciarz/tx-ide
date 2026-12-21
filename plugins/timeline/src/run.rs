//! The terminal and the event loop: raw mode + alternate screen + mouse capture (restored on
//! exit and on panic), keys / mouse / resize multiplexed with the refresh tick.
//!
//! `C` opens the settings panel; its changes are saved to `config.yaml` here ([`Store`]), and a
//! hand edit of the file (the panel's `e`, or any editor) is picked up on the refresh tick. A
//! change that can't be saved (a read-only config) is reported with the YAML to add by hand.
//!
//! f, a and p show the cursor lane's session through tx-client ([`Ui::show_session`]):
//! f focuses it (the pane already showing it, else opened from the pane the timeline was
//! opened in), a lets the operator pick a pane to attach it into (attach-to), p nest-attaches it
//! in a full-screen popup. Enter focuses the linked `timeline-peek` pane if one is attached
//! (otherwise it does nothing). Run in a pane, the loop does it itself. The
//! resident (viewed through a popup) cannot reach the outer client, so it leaves `<mode> <name>`
//! in [`GOTO_OPTION`] on its own tmux session and detaches; `tx _timeline-attach`, which runs
//! on the outer client, picks it up. Every tmux call goes through `tx-client` against the core's
//! own server.

use std::io::{self, Read};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind, KeyModifiers,
    MouseEventKind,
};
use ratatui::crossterm::execute;

use tx_client::message::{resolve_via, send_as_operator, sent_confirmation};
use tx_client::settings::{Store, Values};
use tx_client::show::Show;
use tx_client::tmux::Ui;
use tx_core::{CoreError, TxCore};

use super::app::App;
use super::focus::{self, FocusEntry};
use super::model::{Builder, Payload, load_sessions, transcripts};
use super::settings::{Settings, declarations};
use super::{PLUGIN_ID, ui};

/// How often the store and transcripts are re-read while idle.
pub const TICK: Duration = Duration::from_secs(3);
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
        .into_iter()
        .filter_map(|entry| {
            (entry.agent.state == tx_core::LlmEngineState::Waiting)
                .then_some(entry.agent.waiting_on)
                .flatten()
                .map(|waiting_on| (entry.target, waiting_on))
        })
        .collect();
    for (host_name, remote_tag, raw) in tx_client::remote::cached_timelines(core) {
        built.merge_remote_json(
            &host_name,
            &remote_tag,
            &raw,
            &waiting_targets,
            &remote_waiting_on,
        );
    }
    let attached = Ui::from_core(core).attached_sessions();
    for lane in &mut built.lanes {
        lane.attached = lane.live
            && lane.state != "ended"
            && tx_client::tmux::is_attached(&lane.name, &attached);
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
    let mut terminal = ratatui::try_init()?;
    execute!(io::stdout(), EnableMouseCapture)?;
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
    let _ = execute!(io::stdout(), DisableMouseCapture);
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

fn sync_focus(
    app: &App,
    tmux: &Ui,
    focus_key: Option<&str>,
    last_focus: &mut Option<FocusEntry>,
) {
    let Some(lane) = app.cursor_lane() else {
        return;
    };
    let entry = FocusEntry::from_lane(lane);
    if last_focus.as_ref() != Some(&entry) {
        focus::publish(tmux, focus_key, &entry);
        *last_focus = Some(entry);
    }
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
    let mut last_focus: Option<FocusEntry> = None;
    sync_focus(app, tmux, focus_key, &mut last_focus);
    let mut next_tick = Instant::now() + TICK;
    let mut last_wheel_zoom: Option<Instant> = None;
    let mut pending_event: Option<Event> = None;
    while !app.quit {
        terminal.draw(|frame| ui::render(app, frame))?;
        let first_event = match pending_event.take() {
            Some(event) => Some(event),
            None => {
                let wait = next_tick.saturating_duration_since(Instant::now());
                if event::poll(wait)? {
                    Some(event::read()?)
                } else {
                    None
                }
            }
        };
        if let Some(event) = first_event {
            dispatch(app, terminal, event, &mut last_wheel_zoom)?;
            // drain what arrived in the same burst (wheel notches, drag moves)
            while event::poll(Duration::ZERO)? {
                dispatch(app, terminal, event::read()?, &mut last_wheel_zoom)?;
            }
            sync_focus(app, tmux, focus_key, &mut last_focus);
        }
        if let Some((sid, name, text)) = app.send_message.take() {
            let outcome = if tx_client::remote::split_target(&name).is_some() {
                tx_client::remote::send_message(core, &name, &text)
            } else {
                core.resolve(&sid)
                    .and_then(|id| send_as_operator(core, &id, &text, resolve_via(core)))
                    .map(drop)
                    .map_err(|error| error.to_string())
            };
            match outcome {
                Ok(()) => app.status = Some(sent_confirmation(&name)),
                Err(error) => app.notice = Some(error),
            }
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
            jump(app, pick, core, tmux, resident)?;
        }
        if app.goto_peek {
            app.goto_peek = false;
            focus_peek(tmux, resident, focus_key)?;
        }
        if let Some(index) = app.artifacts.take() {
            open_artifacts(app, index, core, tmux, resident, terminal)?;
        }
        if Instant::now() >= next_tick {
            reload(app, store);
            let now = tx_core::events::now();
            // A store hiccup keeps the last frame; the next tick retries.
            if let Ok(payload) = payload(core, builder, days_for(days, app.window()), now) {
                app.refresh(payload, now);
                sync_focus(app, tmux, focus_key, &mut last_focus);
            }
            next_tick = Instant::now() + TICK;
        }
        if app.quit
            && let Some(session) = resident
        {
            detach_session(tmux, session)?;
            app.quit = false;
            pending_event = wait_while_detached(tmux, session)?;
            last_focus = None;
            sync_focus(app, tmux, focus_key, &mut last_focus);
            next_tick = Instant::now();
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
    execute!(io::stdout(), DisableMouseCapture)?;
    ratatui::restore();
    // through the shell, so an editor given with its flags (`code -w`) runs as written
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("sh")
        .arg(path)
        .status();
    *terminal = ratatui::try_init()?;
    execute!(io::stdout(), EnableMouseCapture)?;
    terminal.clear()?;
    status.map(drop)
}

/// A pick on lane `index`: show its session that way, or tell the user why not. A focus on a
/// session no pane shows is declined here, with the timeline still open.
fn jump(
    app: &mut App,
    (show, index): (Show, usize),
    core: &TxCore,
    tmux: &Ui,
    resident: Option<&str>,
) -> io::Result<()> {
    let lane = &app.payload.lanes[index];
    let outcome = if !lane.live {
        Err("not running".to_owned())
    } else {
        match resident {
            Some(session) => tmux
                .set_session_option(
                    session,
                    GOTO_OPTION,
                    &format!("{} {}", show.name(), lane.name),
                )
                .map_err(|error| error.to_string())
                .and_then(|()| detach_session(tmux, session).map_err(|e| e.to_string())),
            None => show_here(core, tmux, show, &lane.name),
        }
    };
    if let Err(reason) = outcome {
        app.notice = Some(format!("{}: {reason}", lane.name));
    }
    Ok(())
}

/// Focuses the linked `timeline-peek[-<key>]` pane if it exists and is attached; otherwise
/// does nothing (leaving the timeline right where it is).
fn focus_peek(tmux: &Ui, resident: Option<&str>, focus_key: Option<&str>) -> io::Result<()> {
    let peek_session = focus::peek_session_name(focus_key);
    if !tmux.has_session(&peek_session) {
        return Ok(());
    }
    match resident {
        Some(session) => {
            let client = tmux
                .session_option(session, CLIENT_OPTION)
                .or_else(|| tmux.display_message("#{client_name}", None));
            let Some(client) = client else {
                return Ok(());
            };
            let Some((_, outer_session)) = tmux.outer_client(&client) else {
                return Ok(());
            };
            if tmux.pane_for_session(&peek_session, &outer_session).is_none() {
                return Ok(());
            }
            if tmux
                .set_session_option(session, GOTO_OPTION, &format!("focus {peek_session}"))
                .is_ok()
            {
                detach_session(tmux, session)?;
            }
        }
        None => {
            let Some(client) = tmux.display_message("#{client_name}", None) else {
                return Ok(());
            };
            let _ = tmux.focus_session(&client, &peek_session);
        }
    }
    Ok(())
}

/// Shows session `name` from the pane this timeline runs in.
fn show_here(core: &TxCore, tmux: &Ui, show: Show, name: &str) -> Result<(), String> {
    let session = if tx_client::remote::split_target(name).is_some() {
        tx_client::remote::ensure_proxy(core, tmux, name)?
    } else {
        name.to_owned()
    };
    let client = tmux
        .display_message("#{client_name}", None)
        .ok_or_else(|| "not inside tmux".to_owned())?;
    let pane = tmux.current_pane_id();
    tmux.show_session(&client, show, &session, pane.as_deref())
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
    let client = match resident {
        Some(session) => tmux
            .session_option(session, CLIENT_OPTION)
            .or_else(|| tmux.display_message("#{client_name}", None)),
        None => tmux.display_message("#{client_name}", None),
    };
    let Some(client) = client else {
        app.notice = Some(format!("{}: not inside tmux", lane.name));
        return Ok(());
    };
    let pane = match resident {
        Some(session) => tmux.session_option(session, PANE_OPTION),
        None => tmux.current_pane_id(),
    };
    execute!(io::stdout(), DisableMouseCapture)?;
    let mut command = Command::new(tx_core::sdk::tx_bin());
    command
        .args(core.config().cli_arguments())
        .args(["ui", "artifacts", &lane.sid, "--overlay"])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped());
    if resident.is_some() {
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
    let _ = execute!(io::stdout(), EnableMouseCapture);
    terminal.clear()?;
    match outcome {
        Ok(true) => {
            if let Some(session) = resident {
                detach_session(tmux, session)?;
            }
        }
        Ok(false) => {}
        Err(reason) => app.notice = Some(format!("{}: {reason}", lane.name)),
    }
    Ok(())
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
    let mut app = App::new(payload, now, saved, run);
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
