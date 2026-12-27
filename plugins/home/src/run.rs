//! The terminal loop: feed key presses to the [`Home`], keep its data fresh, return what it
//! chose. Data comes from a worker thread (git lookups and tmux calls never hold up a key or a
//! frame): the loop asks it for a fresh [`Context`] every [`REFRESH`], for a
//! [`Detail`](crate::model::Detail) as soon as an unfolded row lacks one, and for the git
//! lookups a context left provisional (a worktree's project and branch) right after that context
//! arrived; each reply replaces the home's context. A context never waits for git, so the first
//! paint waits at most [`FIRST_DATA`] for it; until it arrives the list says it is loading.
//! Every queued event is handled before a frame is drawn. A frame follows a key, a resize or a
//! reply at once; while a spinner shows or a focused backdrop animates, frames also come at its
//! rate, never more often however many events arrive. Unfocused, the backdrop's clock stops.
//! While no client can see the pane the loop is parked: it draws nothing, the backdrop's clock
//! stops and nothing is gathered; every [`REFRESH`] the worker only looks for a client, and the
//! loop sleeps in between. A look that finds one, or any event but a lost focus, wakes it and
//! asks for a fresh context. A home that starts unseen still draws until a frame has shown its
//! first context, so an attach never finds a blank pane.
//! The terminal is not asked for its size at every frame: a resize event sets it, and each
//! refresh looks again, as a resize before the first `poll` sends no event. An ordinary frame
//! leaves in one write, a whole repaint in a few.
//! Raw mode and the alternate screen are restored on every exit path. Keys pass [`accept`]
//! first: no chords, and a home opened by an attach starts with a [`GRACE`] period.

use std::io::{self, BufWriter, Stdout};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    self, DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture, Event,
    KeyCode, KeyEventKind, KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Position, Rect, Size};
use ratatui::prelude::CrosstermBackend;
use ratatui::{Terminal, TerminalOptions, Viewport};
use tx_client::tmux::Ui;
use tx_core::{LlmEngineState, TxCore};

use crate::backdrop::{self, Backdrop};
use crate::data;
use crate::detail::detail;
use crate::model::{Action, AssistantState, Context, GRACE, Home, Outcome, accept};
use crate::project::ProjectCache;
use crate::ui::{self, FPS};

/// How often the data is gathered again.
pub const REFRESH: Duration = Duration::from_secs(1);
/// How long the first frame waits for the first context.
pub const FIRST_DATA: Duration = Duration::from_millis(60);
/// How often a parked loop takes up the reply it waits for: what a waking look adds to its delay.
const PARKED_TICK: Duration = Duration::from_millis(50);
/// What stdout's writer holds: an ordinary frame, at most 8 KB, many times over. A whole repaint
/// is larger and leaves in several writes, for less memory held.
const FRAME_BYTES: usize = 64 * 1024;

/// A terminal with a fixed viewport, which ratatui never resizes by itself.
type Screen = Terminal<CrosstermBackend<BufWriter<Stdout>>>;

pub struct Options {
    /// Opened by an attach: the [`GRACE`] period applies.
    pub first: bool,
    /// The prefix+m popup: Ctrl-c closes it (on the floor it does nothing).
    pub popup: bool,
    /// The session the pane showed before the TUI came back; its row is selected once listed.
    pub returned_from: Option<String>,
    /// This open started `assistant warm`: until its record exists the header says `creating`.
    pub warming: bool,
}

enum Request {
    Context,
    /// The detail of the agent with this id.
    Detail(String),
    /// The git lookups the last context left due, then the context again.
    Projects,
    /// Only whether a client can see the pane: all a parked loop asks.
    Look,
}

/// A context, and whether git lookups are due for it (see [`ProjectCache::is_due`]).
struct Gathered {
    context: Context,
    lookups_due: bool,
}

/// What the worker sends back for one request.
struct Answer {
    /// Whether a client can see the pane; `None` when tmux was not asked.
    seen: Option<bool>,
    /// `None` for a look, which gathers nothing.
    gathered: Option<Gathered>,
}

type Reply = Result<Answer, String>;

pub fn run(core: &TxCore, home: &mut Home, options: &Options) -> io::Result<Option<Action>> {
    std::thread::scope(|scope| {
        let (requests, worker_requests) = channel();
        let (worker_replies, replies) = channel();
        // The popup is on a client's screen as long as it runs.
        let pane = std::env::var("TMUX_PANE").ok().filter(|_| !options.popup);
        scope.spawn(move || worker(core, pane.as_deref(), &worker_requests, &worker_replies));
        let catalogue = backdrop::catalogue();
        home.set_themed(catalogue.is_some());
        let mut theme = catalogue.and_then(|catalogue| catalogue.start);
        let mut backdrop = catalogue
            .zip(theme)
            .map(|(catalogue, index)| (catalogue.themes[index].1)());
        // For raw mode, the alternate screen and the panic hook; its terminal draws nothing.
        let area = ratatui::try_init()?.get_frame().area();
        let writer = BufWriter::with_capacity(FRAME_BYTES, io::stdout());
        let mut terminal = Terminal::with_options(
            CrosstermBackend::new(writer),
            TerminalOptions {
                viewport: Viewport::Fixed(area),
            },
        )?;
        if backdrop.is_some() {
            execute!(io::stdout(), EnableMouseCapture, EnableFocusChange)?;
        }
        let result = event_loop(
            home,
            options,
            &mut terminal,
            &requests,
            &replies,
            &mut theme,
            &mut backdrop,
        );
        if backdrop.is_some() {
            let _ = execute!(io::stdout(), DisableMouseCapture, DisableFocusChange);
        }
        ratatui::restore();
        // Dropping `requests` ends the worker once its current request is done.
        result
    })
}

/// Answers every request but a look with the whole context, the details it gathered so far
/// included, and whether git lookups are due. A context that cannot be read is the last reply.
/// `pane` is the one the loop draws in, `None` when it counts as seen whatever tmux says.
fn worker(
    core: &TxCore,
    pane: Option<&str>,
    requests: &Receiver<Request>,
    replies: &Sender<Reply>,
) {
    let ui = Ui::from_core(core);
    let mut cache = ProjectCache::new();
    let mut context = Context::default();
    for request in requests {
        let regather = match request {
            Request::Context => true,
            Request::Projects => {
                cache.look_up_due();
                true
            }
            Request::Detail(id) => {
                // An agent whose record went away gets no detail; the next context drops its row.
                if let Ok(agent) = core
                    .resolve(&id)
                    .and_then(|agent_id| core.get_agent(&agent_id))
                {
                    context.details.insert(id, detail(core, &mut cache, &agent));
                }
                false
            }
            Request::Look => {
                let answer = Answer {
                    seen: pane.map(|pane| data::seen(&ui, pane)),
                    gathered: None,
                };
                if replies.send(Ok(answer)).is_err() {
                    return;
                }
                continue;
            }
        };
        let mut seen = None;
        if regather {
            match data::context(core, &ui, &mut cache, Some(&context), pane) {
                Ok((fresh, fresh_seen)) => {
                    context = fresh;
                    seen = Some(fresh_seen);
                }
                Err(error) => {
                    let _ = replies.send(Err(error.to_string()));
                    return;
                }
            }
        }
        let gathered = Gathered {
            context: context.clone(),
            lookups_due: cache.is_due(),
        };
        let answer = Answer {
            seen,
            gathered: Some(gathered),
        };
        if replies.send(Ok(answer)).is_err() {
            return;
        }
    }
}

/// The loop's side of the worker: what is asked and not yet answered.
struct Data<'a> {
    requests: &'a Sender<Request>,
    replies: &'a Receiver<Reply>,
    outstanding: usize,
    refreshed: Instant,
    /// No client can see the pane, as far as tmux last said and no event has said otherwise.
    parked: bool,
    /// The detail last asked for, so a row is asked for once.
    asked: Option<String>,
    returned_from: Option<String>,
    warming: bool,
}

impl Data<'_> {
    fn ask(&mut self, request: Request) -> io::Result<()> {
        self.requests
            .send(request)
            .map_err(|_| io::Error::other("the data worker stopped"))?;
        self.outstanding += 1;
        Ok(())
    }

    /// Ends the parking, if any, and asks for fresh data at once.
    fn wake(&mut self) -> io::Result<()> {
        if self.parked {
            self.parked = false;
            self.ask(Request::Context)?;
            self.refreshed = Instant::now();
        }
        Ok(())
    }

    /// Parks or wakes as the reply says, and replaces the home's context when it brings one; the
    /// first one selects the row the pane returned from. Asks for the lookups a context left
    /// due, unless parked or another reply is still to come.
    fn apply(&mut self, home: &mut Home, reply: Reply) -> io::Result<()> {
        self.outstanding -= 1;
        let Answer { seen, gathered } = reply.map_err(io::Error::other)?;
        match seen {
            // A look brought no data; a context that says seen is fresh already.
            Some(true) if gathered.is_none() => self.wake()?,
            Some(seen) => self.parked = !seen,
            None => {}
        }
        let Some(Gathered {
            mut context,
            lookups_due,
        }) = gathered
        else {
            return Ok(());
        };
        if lookups_due && !self.parked && self.outstanding == 0 {
            self.ask(Request::Projects)?;
        }
        if self.warming
            && matches!(
                context.assistant,
                AssistantState::Absent | AssistantState::Stopped { .. }
            )
        {
            context.assistant = AssistantState::Creating;
        }
        home.replace_context(context);
        if let Some(name) = self.returned_from.take() {
            home.select_session(&name);
        }
        Ok(())
    }

    /// Takes every reply that arrived; whether any did.
    fn receive(&mut self, home: &mut Home) -> io::Result<bool> {
        let mut received = false;
        loop {
            match self.replies.try_recv() {
                Ok(reply) => {
                    self.apply(home, reply)?;
                    received = true;
                }
                Err(TryRecvError::Empty) => return Ok(received),
                Err(TryRecvError::Disconnected) => {
                    return Err(io::Error::other("the data worker stopped"));
                }
            }
        }
    }

    /// How long a parked loop may sleep: until the next look is due, or a short tick while a
    /// reply is still to come. An event ends the sleep either way.
    fn parked_wait(&self) -> Duration {
        if self.outstanding > 0 {
            PARKED_TICK
        } else {
            REFRESH.saturating_sub(self.refreshed.elapsed())
        }
    }

    /// Asks for the detail an unfolded row lacks, and for fresh data once [`REFRESH`] passed;
    /// parked, only for a look then.
    fn request(&mut self, home: &Home) -> io::Result<()> {
        let wanted = home.needs_detail();
        if !self.parked && wanted != self.asked {
            if let Some(id) = &wanted {
                self.ask(Request::Detail(id.clone()))?;
            }
            self.asked = wanted;
        }
        if self.outstanding == 0 && self.refreshed.elapsed() >= REFRESH {
            self.ask(if self.parked {
                Request::Look
            } else {
                Request::Context
            })?;
            self.refreshed = Instant::now();
        }
        Ok(())
    }
}

/// Whether the starting spinner shows: an agent or the assistant is starting.
fn spinning(home: &Home) -> bool {
    home.context
        .agents
        .iter()
        .any(|agent| agent.state == LlmEngineState::Starting)
        || matches!(
            home.context.assistant,
            AssistantState::Creating | AssistantState::Starting
        )
}

fn event_loop(
    home: &mut Home,
    options: &Options,
    terminal: &mut Screen,
    requests: &Sender<Request>,
    replies: &Receiver<Reply>,
    theme: &mut Option<usize>,
    backdrop: &mut Option<Box<dyn Backdrop>>,
) -> io::Result<Option<Action>> {
    let started = Instant::now();
    let mut clock = Clock::new(started);
    let mut data = Data {
        requests,
        replies,
        outstanding: 0,
        refreshed: started,
        parked: false,
        asked: None,
        returned_from: options.returned_from.clone(),
        warming: options.warming,
    };
    data.ask(Request::Context)?;
    match replies.recv_timeout(FIRST_DATA) {
        Ok(reply) => data.apply(home, reply)?,
        Err(RecvTimeoutError::Timeout) => {}
        Err(RecvTimeoutError::Disconnected) => {
            return Err(io::Error::other("the data worker stopped"));
        }
    }
    // The terminal's size as last heard; the viewport follows it at the next frame.
    let mut size = terminal.get_frame().area().as_size();
    let mut focused = true;
    let mut changed = true;
    // Whether a frame has shown a context.
    let mut painted = false;
    let mut last_frame = started;
    let mut scratch = ratatui::buffer::Buffer::default();
    loop {
        if data.receive(home)? {
            changed = true;
            size = terminal.size()?;
        }
        changed |= home.expire_notice(Instant::now());
        data.request(home)?;
        if focused && !data.parked {
            clock.resume(Instant::now());
        } else {
            clock.pause(Instant::now());
        }
        let animating = clock.running() && backdrop.is_some();
        let interval = match &backdrop {
            Some(backdrop) if animating => {
                Duration::from_millis(1000 / backdrop.frames_per_second())
            }
            _ => Duration::from_millis(1000 / FPS),
        };
        let periodic = !data.parked && (animating || spinning(home));
        if (changed && (!data.parked || !painted)) || (periodic && last_frame.elapsed() >= interval)
        {
            last_frame = Instant::now();
            follow_size(terminal, size)?;
            terminal.draw(|f| {
                ui::draw_frame_with_scratch(
                    home,
                    backdrop
                        .as_deref_mut()
                        .map(|backdrop| backdrop as &mut dyn Backdrop),
                    clock.elapsed(last_frame),
                    f.area(),
                    f.buffer_mut(),
                    &mut scratch,
                );
            })?;
            changed = false;
            painted = !home.is_loading();
        }
        let mut wait = if data.parked {
            data.parked_wait()
        } else if periodic {
            (last_frame + interval).saturating_duration_since(Instant::now())
        } else {
            interval
        };
        // Every queued event is handled before the next frame, so a backlog costs one frame.
        while event::poll(wait)? {
            wait = Duration::ZERO;
            let event = event::read()?;
            if event != Event::FocusLost {
                data.wake()?;
            }
            let key = match event {
                Event::Key(key) if key.kind == KeyEventKind::Press => key,
                Event::Mouse(event) => {
                    if let Some(backdrop) = backdrop.as_deref_mut() {
                        backdrop.mouse(event);
                    }
                    continue;
                }
                Event::FocusLost => {
                    focused = false;
                    continue;
                }
                Event::FocusGained => {
                    focused = true;
                    changed = true;
                    continue;
                }
                Event::Resize(width, height) => {
                    size = Size::new(width, height);
                    changed = true;
                    continue;
                }
                _ => continue,
            };
            if options.popup
                && key.modifiers.contains(KeyModifiers::CONTROL)
                && key.code == KeyCode::Char('c')
            {
                return Ok(None);
            }
            let in_grace = options.first && started.elapsed() < GRACE;
            let Some(code) = accept(key.code, key.modifiers, in_grace) else {
                continue;
            };
            changed = true;
            match home.key(code) {
                Outcome::Stay => {}
                Outcome::Close => return Ok(None),
                Outcome::Run(action) => return Ok(Some(action)),
                Outcome::NextTheme => {
                    let catalogue = backdrop::catalogue().expect("`b` needs a catalogue");
                    let was_on = backdrop.is_some();
                    *theme = backdrop::next(*theme, catalogue.themes.len());
                    let chosen = theme.map(|index| &catalogue.themes[index]);
                    *backdrop = chosen.map(|(_, constructor)| constructor());
                    match modes_change(was_on, backdrop.is_some()) {
                        Some(true) => {
                            execute!(io::stdout(), EnableMouseCapture, EnableFocusChange)?;
                        }
                        Some(false) => {
                            execute!(io::stdout(), DisableMouseCapture, DisableFocusChange)?;
                        }
                        None => {}
                    }
                    let name = chosen.map(|(name, _)| *name);
                    (catalogue.remember)(name);
                    home.notify(format!("theme: {}", name.unwrap_or("off")), Instant::now());
                    focused = true;
                    clock = Clock::new(Instant::now());
                }
            }
        }
    }
}

/// Resizes the viewport to `size` if it differs: ratatui clears the screen then, and the next
/// frame repaints all of it.
fn follow_size(terminal: &mut Screen, size: Size) -> io::Result<()> {
    let area = Rect::from((Position::ORIGIN, size));
    if terminal.get_frame().area() != area {
        terminal.resize(area)?;
    }
    Ok(())
}

/// What to do with mouse capture and focus reporting when the backdrop goes from `before` to
/// `after`: `Some(true)` turns them on, `Some(false)` off, `None` leaves them.
fn modes_change(before: bool, after: bool) -> Option<bool> {
    (before != after).then_some(after)
}

/// The backdrop's time: it stands still while the pane is unfocused or unseen.
struct Clock {
    started: Instant,
    /// Time spent unfocused before the current focus.
    paused: Duration,
    lost: Option<Instant>,
}

impl Clock {
    fn new(started: Instant) -> Self {
        Self {
            started,
            paused: Duration::ZERO,
            lost: None,
        }
    }

    fn running(&self) -> bool {
        self.lost.is_none()
    }

    fn pause(&mut self, now: Instant) {
        self.lost.get_or_insert(now);
    }

    fn resume(&mut self, now: Instant) {
        if let Some(lost) = self.lost.take() {
            self.paused += now - lost;
        }
    }

    fn elapsed(&self, now: Instant) -> Duration {
        self.lost.unwrap_or(now) - self.started - self.paused
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AgentRow;

    fn agent(state: LlmEngineState) -> AgentRow {
        AgentRow {
            id: "id".into(),
            name: "a".into(),
            tag: String::new(),
            state,
            waiting: false,
            waiting_on: None,
            age_at: 0.0,
            branch: None,
            chats: 0,
            project: 0,
            is_assistant: false,
        }
    }

    #[test]
    fn only_a_starting_agent_or_assistant_spins() {
        let mut home = Home::new(Context::default());
        assert!(!spinning(&home));
        home.context.agents = vec![agent(LlmEngineState::Idle)];
        assert!(!spinning(&home));
        home.context.agents = vec![agent(LlmEngineState::Starting)];
        assert!(spinning(&home));
        home.context.agents.clear();
        home.context.assistant = AssistantState::Creating;
        assert!(spinning(&home));
    }

    #[test]
    fn cycling_to_off_and_back_toggles_the_terminal_modes() {
        assert_eq!(modes_change(true, true), None);
        assert_eq!(modes_change(true, false), Some(false));
        assert_eq!(modes_change(false, false), None);
        assert_eq!(modes_change(false, true), Some(true));
    }

    #[test]
    fn the_backdrop_clock_stands_still_while_unfocused() {
        let started = Instant::now();
        let at = |seconds| started + Duration::from_secs(seconds);
        let mut clock = Clock::new(started);
        assert_eq!(clock.elapsed(at(2)), Duration::from_secs(2));
        clock.pause(at(2));
        clock.pause(at(3));
        assert!(!clock.running());
        assert_eq!(clock.elapsed(at(10)), Duration::from_secs(2));
        clock.resume(at(10));
        clock.resume(at(11));
        assert!(clock.running());
        assert_eq!(clock.elapsed(at(12)), Duration::from_secs(4));
    }

    #[test]
    fn an_unseen_home_only_looks_until_a_client_or_an_event_wakes_it() {
        let (requests, asked) = channel();
        let (_worker_replies, replies) = channel();
        let mut data = Data {
            requests: &requests,
            replies: &replies,
            outstanding: 0,
            refreshed: Instant::now(),
            parked: false,
            asked: None,
            returned_from: None,
            warming: false,
        };
        let mut home = Home::new(Context::default());
        let context = |seen| {
            Ok(Answer {
                seen: Some(seen),
                gathered: Some(Gathered {
                    context: Context::default(),
                    lookups_due: true,
                }),
            })
        };
        let look = |seen| {
            Ok(Answer {
                seen: Some(seen),
                gathered: None,
            })
        };
        let due = |data: &mut Data| data.refreshed -= REFRESH;

        data.outstanding = 1;
        data.apply(&mut home, context(false)).unwrap();
        assert!(data.parked);
        assert!(asked.try_recv().is_err(), "no lookups while parked");
        data.request(&home).unwrap();
        assert!(asked.try_recv().is_err(), "the look is not due yet");
        assert!(data.parked_wait() > PARKED_TICK, "asleep until then");
        due(&mut data);
        data.request(&home).unwrap();
        assert!(matches!(asked.try_recv(), Ok(Request::Look)));
        assert_eq!(data.parked_wait(), PARKED_TICK);
        data.apply(&mut home, look(false)).unwrap();
        assert!(data.parked);

        data.outstanding = 1;
        data.apply(&mut home, look(true)).unwrap();
        assert!(!data.parked);
        assert!(matches!(asked.try_recv(), Ok(Request::Context)));

        data.apply(&mut home, context(false)).unwrap();
        data.wake().unwrap();
        assert!(!data.parked);
        assert!(matches!(asked.try_recv(), Ok(Request::Context)));
        data.wake().unwrap();
        assert!(asked.try_recv().is_err(), "awake already");
    }

    #[test]
    fn the_worker_answers_with_the_details_it_gathered() {
        let (requests, worker_requests) = channel();
        let (worker_replies, replies) = channel();
        let dir = tempfile::Builder::new()
            .prefix("tx")
            .tempdir_in("/tmp")
            .unwrap();
        let core = TxCore::open(tx_core::CoreConfig::new(tx_core::Directories::under(
            dir.path().join("state"),
        )))
        .unwrap();
        let core = &core;
        std::thread::scope(|scope| {
            scope.spawn(move || worker(core, None, &worker_requests, &worker_replies));
            let gathered = || replies.recv().unwrap().unwrap().gathered.unwrap();
            requests.send(Request::Context).unwrap();
            let first = gathered();
            assert!(first.context.agents.is_empty());
            assert!(!first.lookups_due);
            requests.send(Request::Detail("nosuch".into())).unwrap();
            assert!(gathered().context.details.is_empty());
            requests.send(Request::Projects).unwrap();
            assert!(!gathered().lookups_due);
            requests.send(Request::Look).unwrap();
            assert!(replies.recv().unwrap().unwrap().gathered.is_none());
            drop(requests);
        });
    }
}
