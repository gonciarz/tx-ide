//! The terminal and the event loop: raw mode, the alternate screen and mouse capture, restored
//! on exit and on panic.
//!
//! Every [`REFRESH`] the loop re-reads the records, follows core's log and reads what the
//! transcripts appended; each new message starts a pulse. It draws at [`FAST_FRAME`] while a
//! pulse is in flight and at [`FRAME`] otherwise, enough for the breathing and the spinner.
//!
//! Keys ask for [`Request`]s. Send, fork, stop and respawn run as `tx` verbs in the background
//! ([`crate::actions`]). Enter and f (show the agent) need the operator's terminal: run in a
//! pane, the loop does it itself, while the resident (viewed through a popup) leaves the request
//! in [`AFTER_OPTION`] on its own tmux session and detaches so `tx _graph-open` carries it out
//! once the popup has closed. `A` opens the shared `tx ui artifacts --overlay` modal right over
//! the graph so Esc/q returns straight back.

use std::io::{self, Read};
use std::process::Stdio;
use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind,
};
use ratatui::crossterm::execute;
use tx_client::show::Show;
use tx_client::tmux::Ui;
use tx_core::core::LOG_FILE;
use tx_core::{Agent, LlmEngineState, TxCore};

use crate::actions::{self, Runner, Tx};
use crate::app::{App, Request, Source};
use crate::model::{self, Filter, LogTail, TranscriptReader};
use crate::ui;

/// The redraw pace with nothing travelling: enough for the spinner and the breathing.
pub const FRAME: Duration = Duration::from_millis(250);
/// The redraw pace while a pulse is in flight.
pub const FAST_FRAME: Duration = Duration::from_millis(33);
/// How often the records, the log and the transcripts are read again.
pub const REFRESH: Duration = Duration::from_secs(1);
/// Session option on the resident's tmux session: what to do once the popup closed,
/// `<mode> <agent name>` (a [`Show`]) or `artifacts <agent id>`.
pub const AFTER_OPTION: &str = "@tx_graph_after";
/// Session option on the resident's tmux session: the outer tmux client viewing the popup.
pub const CLIENT_OPTION: &str = "@tx_graph_client";
/// Session option on the resident's tmux session: the pane where prefix+g was pressed.
pub const PANE_OPTION: &str = "@tx_graph_pane";

/// What a live view reads from: core, the log it follows and the transcripts it follows.
pub struct Feed<'a> {
    core: &'a TxCore,
    log: LogTail,
    transcripts: TranscriptReader,
}

impl<'a> Feed<'a> {
    pub fn new(core: &'a TxCore) -> Self {
        Self {
            core,
            log: LogTail::new(core.config().directories.data.join(LOG_FILE)),
            transcripts: TranscriptReader::default(),
        }
    }

    /// The records, the window's messages (following starts after them) and each agent's
    /// context.
    pub fn source(&mut self, now: f64, window: f64) -> io::Result<Source> {
        let messages = self.log.backfill(now - window, now)?;
        let mut source = Source {
            messages,
            ..Source::default()
        };
        self.reload(&mut source, now, window)?;
        Ok(source)
    }

    /// Reads the records and the contexts again; returns the messages appended to the log.
    pub fn refresh(
        &mut self,
        source: &mut Source,
        now: f64,
        window: f64,
    ) -> io::Result<Vec<model::Message>> {
        let messages = self.log.follow()?;
        self.reload(source, now, window)?;
        Ok(messages)
    }

    fn reload(&mut self, source: &mut Source, now: f64, window: f64) -> io::Result<()> {
        source.agents = model::load_agents(self.core).map_err(io::Error::other)?;
        let lively = |agent: &&Agent| {
            agent.state != LlmEngineState::Ended
                || agent.last_activity_at.unwrap_or(agent.last_modified_at) >= now - window
        };
        source.contexts.clear();
        for agent in source.agents.iter().filter(lively) {
            let Some(conversation) = self.core.conversation(&agent.id).ok().flatten() else {
                continue;
            };
            if let Some(context) = self.transcripts.context(&conversation.transcript_path) {
                source.contexts.insert(agent.id.clone(), context);
            }
        }
        Ok(())
    }
}

/// The header's brand: `TX_APPNAME`, as `tx` reads it (empty counts as unset), else
/// [`crate::app::DEFAULT_BRAND`].
pub fn brand() -> String {
    std::env::var("TX_APPNAME")
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| crate::app::DEFAULT_BRAND.to_owned())
}

/// The source of one snapshot.
pub fn source(core: &TxCore, now: f64, window: f64) -> io::Result<Source> {
    Feed::new(core).source(now, window)
}

/// The agent's artifact menu on `client`, through `tx ui artifacts`.
pub fn artifact_menu(tx: &Tx, target: &str, client: &str, pane: Option<&str>) -> Result<(), String> {
    let mut words = vec![
        "ui".to_owned(),
        "artifacts".to_owned(),
        target.to_owned(),
        "--client".to_owned(),
        client.to_owned(),
    ];
    if let Some(pane) = pane {
        words.extend(["--pane".to_owned(), pane.to_owned()]);
    }
    let output = tx
        .command(&words)
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    Err(String::from_utf8_lossy(&output.stderr)
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap_or("failed")
        .to_owned())
}

/// The popup's nested attach on `session` that pressed the key lets go; another screen's stays.
pub fn detach_session(tmux: &Ui, session: &str) -> io::Result<()> {
    tmux.detach_latest_client(session).map_err(io::Error::other)
}

/// `resident` is the tmux session name of a popup-hosted graph: q and Enter detach it instead
/// of quitting.
pub fn run(core: &TxCore, filter: Filter, window: f64, resident: Option<&str>) -> io::Result<()> {
    let tmux = Ui::from_core(core);
    let mut feed = Feed::new(core);
    let now = tx_core::events::now();
    let mut app = App::new(feed.source(now, window)?, filter, now, window);
    app.brand = brand();
    let mut terminal = ratatui::try_init()?;
    execute!(io::stdout(), EnableMouseCapture)?;
    let tx = Tx::current(core);
    let runner = Runner::new(tx.clone());
    let result = event_loop(
        &mut terminal,
        &mut app,
        &mut feed,
        &Place {
            tmux: &tmux,
            tx: &tx,
            runner: &runner,
            resident,
        },
    );
    let _ = execute!(io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

/// Where requests are carried out.
struct Place<'a> {
    tmux: &'a Ui,
    tx: &'a Tx,
    runner: &'a Runner,
    /// The resident's tmux session, when the view is the popup's resident.
    resident: Option<&'a str>,
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    feed: &mut Feed<'_>,
    place: &Place<'_>,
) -> io::Result<()> {
    let started = Instant::now();
    let mut next_refresh = Instant::now() + REFRESH;
    let mut pending_event: Option<Event> = None;
    while !app.quit {
        app.clock = started.elapsed().as_secs_f64();
        terminal.draw(|frame| ui::render(app, frame))?;
        let first_event = match pending_event.take() {
            Some(event) => Some(event),
            None => {
                let frame = if app.animating() { FAST_FRAME } else { FRAME };
                if event::poll(frame.min(next_refresh.saturating_duration_since(Instant::now())))? {
                    Some(event::read()?)
                } else {
                    None
                }
            }
        };
        if let Some(event) = first_event {
            let mut handle = |ev: Event| match ev {
                Event::Key(key) if key.kind != KeyEventKind::Release => app.handle_key(key),
                Event::Mouse(mouse) => app.handle_mouse(mouse),
                _ => {}
            };
            handle(event);
            while event::poll(Duration::ZERO)? {
                handle(event::read()?);
            }
        }
        if let Some(request) = app.request.take() {
            perform(app, &request, place, terminal)?;
        }
        if let Some(line) = place.runner.finished() {
            app.notice = Some(line);
        }
        if Instant::now() >= next_refresh {
            app.now = tx_core::events::now();
            app.clock = started.elapsed().as_secs_f64();
            // A store or log hiccup keeps the last frame; the next refresh retries.
            if let Ok(messages) = feed.refresh(&mut app.source, app.now, app.window) {
                app.receive(messages);
                app.rebuild();
            }
            next_refresh = Instant::now() + REFRESH;
        }
        if app.quit
            && let Some(session) = place.resident
        {
            detach_session(place.tmux, session)?;
            app.quit = false;
            pending_event = wait_while_detached(place.tmux, session)?;
            next_refresh = Instant::now();
        }
    }
    Ok(())
}

/// Parks a detached resident view with zero redraws or disk polling until a client re-attaches.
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

/// Carries out `request`; a reason it could not shows in the footer.
fn perform(
    app: &mut App,
    request: &Request,
    place: &Place<'_>,
    terminal: &mut ratatui::DefaultTerminal,
) -> io::Result<()> {
    if let Some(words) = actions::words(request) {
        app.notice = Some(place.runner.start(request, words));
        return Ok(());
    }
    if let Request::Artifacts { id, name } = request {
        let target = if tx_client::remote::split_target(name).is_some() {
            name.as_str()
        } else {
            id.as_str()
        };
        return open_artifacts(app, target, name, place, terminal);
    }
    let (after, name) = match request {
        Request::Show { show, name } => {
            if *show == Show::Focus
                && let Err(reason) = check_focus(place, name)
            {
                app.notice = Some(format!("{name}: {reason}"));
                return Ok(());
            }
            (format!("{} {name}", show.name()), name)
        }
        _ => unreachable!("every other request is handled above"),
    };
    let outcome = match place.resident {
        Some(session) => place
            .tmux
            .set_session_option(session, AFTER_OPTION, &after)
            .map_err(|error| error.to_string())
            .and_then(|()| detach_session(place.tmux, session).map_err(|error| error.to_string())),
        None => place
            .tmux
            .terminal_client()
            .map_err(|error| error.to_string())
            .and_then(|client| perform_after(place.tmux, place.tx, &client, None, &after)),
    };
    if let Err(reason) = outcome {
        app.notice = Some(format!("{name}: {reason}"));
    }
    Ok(())
}

/// The client the graph is viewed on: for a resident, the one its popup covers.
fn viewing_client(place: &Place<'_>) -> Option<String> {
    place
        .resident
        .and_then(|session| place.tmux.session_option(session, CLIENT_OPTION))
        .or_else(|| place.tmux.display_message("#{client_name}", None))
}

/// Why a focus on agent `name` would find no pane to go to, with the key that shows it anyway.
fn check_focus(place: &Place<'_>, name: &str) -> Result<(), String> {
    let client = viewing_client(place).ok_or_else(|| "not inside tmux".to_owned())?;
    place
        .tmux
        .check_focus(&client, name)
        .map_err(|reason| format!("{reason} (enter opens it)"))
}

/// Opens the selected agent's artifact list as a centered modal over the graph. Esc/q returns
/// straight back to the graph; picking a row detaches a resident popup so `_artifact-go` acts
/// cleanly on the outer terminal.
fn open_artifacts(
    app: &mut App,
    target: &str,
    name: &str,
    place: &Place<'_>,
    terminal: &mut ratatui::DefaultTerminal,
) -> io::Result<()> {
    let Some(client) = viewing_client(place) else {
        app.notice = Some(format!("{name}: not inside tmux"));
        return Ok(());
    };
    let pane = match place.resident {
        Some(session) => place.tmux.session_option(session, PANE_OPTION),
        None => place.tmux.current_pane_id(),
    };
    execute!(io::stdout(), DisableMouseCapture)?;
    let mut words = vec![
        "ui".to_owned(),
        "artifacts".to_owned(),
        target.to_owned(),
        "--overlay".to_owned(),
    ];
    if place.resident.is_some() {
        words.push("--after-popup".to_owned());
    }
    words.extend(["--client".to_owned(), client]);
    if let Some(pane) = pane {
        words.extend(["--pane".to_owned(), pane]);
    }
    let mut command = place.tx.command(&words);
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped());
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
            if let Some(session) = place.resident {
                detach_session(place.tmux, session)?;
            }
        }
        Ok(false) => {}
        Err(reason) => app.notice = Some(format!("{name}: {reason}")),
    }
    Ok(())
}

/// Carries out an [`AFTER_OPTION`] value on `client`.
/// `pane` is where prefix+g was pressed, when known.
pub fn perform_after(
    tmux: &Ui,
    tx: &Tx,
    client: &str,
    pane: Option<&str>,
    after: &str,
) -> Result<(), String> {
    match after.split_once(' ') {
        Some(("artifacts", id)) => artifact_menu(tx, id, client, pane),
        Some((mode, name)) => {
            let show = Show::parse(mode).ok_or_else(|| format!("unknown request {after:?}"))?;
            let session = if tx_client::remote::split_target(name).is_some() {
                tx_client::remote::ensure_proxy_via(
                    tmux,
                    std::path::Path::new(&tx.program()),
                    tx.arguments(),
                    name,
                )?
            } else {
                name.to_owned()
            };
            tmux.show_session(client, show, &session, pane)
        }
        None => Err(format!("unknown request {after:?}")),
    }
}

/// One frame at `columns` × `rows`, as plain text: no terminal needed.
pub fn snapshot(app: &mut App, columns: u16, rows: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(columns, rows)).expect("test backend");
    terminal
        .draw(|frame| ui::render(app, frame))
        .expect("test backend");
    ui::buffer_text(terminal.backend().buffer())
}
