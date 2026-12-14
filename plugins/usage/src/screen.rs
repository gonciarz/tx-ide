//! The screen: one section per engine, one bar per limit window. It draws the cached readings at
//! once and asks every stale engine on its own thread, so a slow one (agy takes seconds) holds up
//! nothing; each section fills in as its engine answers. `r` asks again, `q` quits.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use tx_client::theme::{Role, active};

use crate::fetch;
use crate::model::{Cache, Engine, Meter, Outcome, Reading, stale};

const FRAME: Duration = Duration::from_millis(250);
const LABEL_WIDTH: usize = 22;
/// After the gauge: the percent (` 100%`), the ahead mark (` ▲`), two spaces, `not started`
/// (the longest time text).
const TAIL_WIDTH: usize = 5 + 2 + 2 + 11;
const KEYS: &str = "r refresh · q quit";

pub struct App {
    pub readings: BTreeMap<Engine, Reading>,
    pub asking: BTreeSet<Engine>,
    pub now: f64,
    cache: Cache,
    data_directory: PathBuf,
    sender: Sender<(Engine, Reading)>,
    receiver: Receiver<(Engine, Reading)>,
}

impl App {
    pub fn new(data_directory: PathBuf) -> Self {
        let cache = Cache::new(&data_directory);
        let (sender, receiver) = mpsc::channel();
        Self {
            readings: cache.load(),
            asking: BTreeSet::new(),
            now: tx_core::events::now(),
            cache,
            data_directory,
            sender,
            receiver,
        }
    }

    /// Starts a fetch for every stale engine not already being asked.
    pub fn ask(&mut self, forced: bool) {
        for engine in Engine::ALL {
            if self.asking.contains(&engine)
                || !stale(engine, self.readings.get(&engine), self.now, forced)
            {
                continue;
            }
            self.asking.insert(engine);
            let sender = self.sender.clone();
            let data_directory = self.data_directory.clone();
            std::thread::spawn(move || {
                let now = tx_core::events::now();
                let outcome = fetch::fetch(engine, now, &data_directory);
                let _ = sender.send((
                    engine,
                    Reading {
                        fetched_at: now,
                        outcome,
                    },
                ));
            });
        }
    }

    /// Takes in what the fetches answered, waiting up to `timeout` for the first.
    pub fn receive(&mut self, timeout: Duration) -> io::Result<()> {
        let Ok(first) = self.receiver.recv_timeout(timeout) else {
            return Ok(());
        };
        for (engine, reading) in std::iter::once(first).chain(self.receiver.try_iter()) {
            self.cache.store(engine, &reading)?;
            self.asking.remove(&engine);
            self.readings.insert(engine, reading);
        }
        Ok(())
    }
}

pub fn run(mut app: App) -> io::Result<()> {
    let mut terminal = ratatui::try_init()?;
    let result = (|| {
        loop {
            app.now = tx_core::events::now();
            app.ask(false);
            terminal.draw(|frame| render(&app, frame))?;
            let wait = if app.asking.is_empty() {
                Duration::from_secs(5)
            } else {
                FRAME
            };
            if event::poll(wait)?
                && let Event::Key(key) = event::read()?
                && key.kind != KeyEventKind::Release
            {
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    KeyCode::Char('r') => app.ask(true),
                    _ => {}
                }
            }
            app.receive(Duration::ZERO)?;
        }
    })();
    ratatui::restore();
    result
}

fn style(role: Role) -> Style {
    active().style(role)
}

/// `2h 13m`, `5d 3h`, `45m`.
pub fn span(seconds: f64) -> String {
    let minutes = (seconds / 60.0).max(0.0) as i64;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours) {
        (0, 0) => format!("{minutes}m"),
        (0, hours) => format!("{hours}h {minutes}m"),
        (days, hours) => format!("{days}d {hours}h"),
    }
}

/// The gauge: `used` of it drawn `━`, the rest `─` (dim), and a `┃` where `elapsed` of the
/// window lies. Usage past the `┃` is ahead of time: a pace that runs out before the reset.
fn gauge(used: f64, elapsed: Option<f64>, width: usize) -> Vec<Span<'static>> {
    let filled = (used * width as f64).round() as usize;
    let marker = elapsed.map(|elapsed| ((elapsed * width as f64) as usize).min(width - 1));
    (0..width)
        .map(|cell| match (Some(cell) == marker, cell < filled) {
            (true, _) => Span::styled("┃", style(Role::Text).add_modifier(Modifier::BOLD)),
            (false, true) => Span::styled("━", style(Role::Text)),
            (false, false) => Span::styled("─", style(Role::Rule)),
        })
        .collect()
}

fn meter_line(meter: &Meter, now: f64, width: usize) -> Line<'static> {
    let gauge_width = width
        .saturating_sub(3 + LABEL_WIDTH + TAIL_WIDTH + 1)
        .clamp(10, 48);
    let used = meter.used.clamp(0.0, 1.0);
    let elapsed = meter
        .resets_at
        .zip(meter.window)
        .map(|(at, window)| (1.0 - (at - now) / window).clamp(0.0, 1.0));
    let ahead = elapsed.is_some_and(|elapsed| used > elapsed);
    let left = match meter.resets_at {
        Some(at) => span(at - now),
        None => "not started".to_owned(),
    };
    let mut spans = vec![Span::styled(
        format!("   {:<LABEL_WIDTH$}", meter.label),
        style(Role::Text),
    )];
    spans.extend(gauge(used, elapsed, gauge_width));
    spans.push(Span::styled(
        format!(" {:>3.0}%", used * 100.0),
        style(Role::Text),
    ));
    spans.push(Span::styled(
        if ahead { " ▲" } else { "  " },
        style(Role::Text).add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(format!("  {left}"), style(Role::Muted)));
    Line::from(spans)
}

/// `title`, then `fill` to the end of `width`.
fn rule(title: Vec<Span<'static>>, fill: &str, width: usize) -> Line<'static> {
    let used = 1 + title.iter().map(Span::width).sum::<usize>();
    let mut spans = vec![Span::raw(" ")];
    spans.extend(title);
    spans.push(Span::styled(
        fill.repeat(width.saturating_sub(used)),
        style(Role::Rule),
    ));
    Line::from(spans)
}

/// How fresh the screen is, quiet beside its title: ` · asking…` while an engine is being
/// asked, else the age of the oldest reading (` · now`, ` · 3m ago`).
fn freshness(app: &App) -> String {
    if !app.asking.is_empty() {
        return " · asking…".to_owned();
    }
    let oldest = app
        .readings
        .values()
        .map(|reading| reading.fetched_at)
        .reduce(f64::min);
    match oldest {
        Some(at) if app.now - at < 60.0 => " · now".to_owned(),
        Some(at) => format!(" · {} ago", span(app.now - at)),
        None => String::new(),
    }
}

pub fn lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(vec![
            Span::styled(" usage", style(Role::Text).add_modifier(Modifier::BOLD)),
            Span::styled(freshness(app), style(Role::Rule)),
            Span::styled(format!("   {KEYS}"), style(Role::Muted)),
        ]),
        Line::default(),
    ];
    for engine in Engine::ALL {
        let reading = app.readings.get(&engine);
        if let Some(Outcome::NotUsed(reason)) = reading.map(|reading| &reading.outcome) {
            lines.push(Line::styled(
                format!(" {}  {reason}", engine.name()),
                style(Role::Muted),
            ));
            lines.push(Line::default());
            continue;
        }
        let mut title = vec![Span::styled(
            engine.name(),
            style(Role::Text).add_modifier(Modifier::BOLD),
        )];
        if let Some(Outcome::Meters {
            plan: Some(plan), ..
        }) = reading.map(|reading| &reading.outcome)
        {
            title.push(Span::styled(format!("  {plan}"), style(Role::Muted)));
        }
        title.push(Span::raw(" "));
        lines.push(rule(title, "─", width));
        match reading.map(|reading| &reading.outcome) {
            // A not-used engine is its one line above.
            None | Some(Outcome::NotUsed(_)) => {}
            Some(Outcome::Meters { meters, .. }) if meters.is_empty() => {
                lines.push(Line::styled("   no limits reported", style(Role::Muted)));
            }
            Some(Outcome::Meters { meters, .. }) => {
                lines.extend(meters.iter().map(|meter| meter_line(meter, app.now, width)));
            }
            Some(Outcome::Failed(reason)) => {
                lines.push(Line::styled(format!("   {reason}"), style(Role::Text)));
            }
        }
        lines.push(Line::default());
    }
    lines
}

fn render(app: &App, frame: &mut Frame) {
    let area: Rect = frame.area();
    frame.render_widget(Paragraph::new(lines(app, area.width as usize)), area);
}
