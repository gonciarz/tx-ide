//! `tx tune models`: a menu over what a model server holds.
//!
//! The `neywa` engine has the commands (`tx neywa models | load | unload`); this is the screen
//! over them, in a popup (`keys.models`). It lists the models the server serves, marks the ones in
//! memory, names the running agents on each, and loads the selected one or unloads them all.
//! A load takes as long as the model is big, so its command runs beside the screen, which keeps
//! showing how far the server is.
//!
//! The screen asks before it does what an agent would notice: loading another model than the
//! one running agents are on (their next turn loads theirs back), and unloading, which drops
//! every model the server holds, the speech models too.

use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::Duration;

use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Wrap};
use serde::Deserialize;
use tx_client::tmux::{Ui, shell_quote};
use tx_core::{TxCore, VerbError, VerbIo};

const USAGE: &str = "usage: tx tune models [--server URL]\n";
const POPUP_COLUMNS: &str = "96";
const POPUP_ROWS: &str = "20";
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// The listing is read again after this many polls with nothing going on.
const IDLE_POLLS: u32 = 4;
/// The kind of a model that answers an agent.
const TEXT_KIND: &str = "text_generation";

/// `tx neywa models --json`, as far as the menu reads it.
#[derive(Clone, Debug, Deserialize, PartialEq)]
struct Listing {
    base_url: String,
    loading: Option<Loading>,
    models: Vec<Model>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct Loading {
    model: Option<String>,
    percent: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct Model {
    id: String,
    loaded: bool,
    kind: Option<String>,
    agents: Vec<String>,
}

/// Something the menu has the engine do to the server.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Request {
    Load(String),
    Unload,
}

/// What a key asks of the loop.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Nothing,
    Quit,
    Refresh,
    Run(Request),
}

struct App {
    /// The server's models, else why there are none.
    listing: Result<Listing, String>,
    selected: usize,
    status: Option<String>,
    /// A question, and what `y` does.
    confirm: Option<(String, Request)>,
    /// What is being done while its command runs.
    busy: Option<String>,
}

impl App {
    fn new(listing: Result<Listing, String>) -> Self {
        Self {
            listing,
            selected: 0,
            status: None,
            confirm: None,
            busy: None,
        }
    }

    fn models(&self) -> &[Model] {
        self.listing
            .as_ref()
            .map_or(&[], |listing| &listing.models[..])
    }

    /// The text model in memory.
    fn held(&self) -> Option<&Model> {
        self.models().iter().find(|model| {
            model.loaded && model.kind.as_deref().is_none_or(|kind| kind == TEXT_KIND)
        })
    }

    fn show(&mut self, listing: Result<Listing, String>) {
        self.listing = listing;
        self.selected = self.selected.min(self.models().len().saturating_sub(1));
    }

    /// What `key` does to the menu, and what it asks of the loop.
    fn press(&mut self, key: KeyEvent) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Outcome::Quit;
        }
        if let Some((_, request)) = self.confirm.take() {
            return match key.code {
                KeyCode::Char('y') => Outcome::Run(request),
                _ => {
                    self.status = Some("left as it is".to_owned());
                    Outcome::Nothing
                }
            };
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Outcome::Quit,
            _ if self.busy.is_some() => {}
            KeyCode::Char('j') | KeyCode::Down if !self.models().is_empty() => {
                self.selected = (self.selected + 1).min(self.models().len() - 1);
            }
            KeyCode::Char('k') | KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Char('r') => return Outcome::Refresh,
            KeyCode::Enter => {
                let Some(model) = self.models().get(self.selected).cloned() else {
                    return Outcome::Nothing;
                };
                if model.loaded {
                    self.status = Some(format!("{} is in memory already", model.id));
                    return Outcome::Nothing;
                }
                let request = Request::Load(model.id.clone());
                match self.held().filter(|held| !held.agents.is_empty()) {
                    Some(held) => {
                        let question = format!(
                            "{} {} on {}, and the next turn there loads it back. Load {} all the same? y / n",
                            held.agents.join(", "),
                            if held.agents.len() == 1 { "is" } else { "are" },
                            held.id,
                            model.id
                        );
                        self.confirm = Some((question, request));
                    }
                    None => return Outcome::Run(request),
                }
            }
            KeyCode::Char('u') => {
                if self.models().iter().any(|model| model.loaded) {
                    self.confirm = Some((
                        "Unload every model the server holds, the speech models too? y / n"
                            .to_owned(),
                        Request::Unload,
                    ));
                } else {
                    self.status = Some("the server holds no model".to_owned());
                }
            }
            _ => {}
        }
        Outcome::Nothing
    }
}

/// tx as this screen was started, for the engine's commands.
#[derive(Clone)]
struct Engine {
    binary: PathBuf,
    arguments: Vec<String>,
    server: Option<String>,
}

impl Engine {
    /// `tx neywa <words> [--server URL]`: what it printed, else what it complained of.
    fn run(&self, words: &[&str]) -> Result<String, String> {
        let mut command = Command::new(&self.binary);
        command.args(&self.arguments).arg("neywa").args(words);
        if let Some(server) = &self.server {
            command.args(["--server", server]);
        }
        let output = command.output().map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        } else {
            // The last line is the failure; a notice of tx's own may stand before it.
            let complaint = String::from_utf8_lossy(&output.stderr);
            let last = complaint.lines().rfind(|line| !line.trim().is_empty());
            Err(last
                .unwrap_or_default()
                .trim_start_matches("tx: ")
                .to_owned())
        }
    }

    fn listing(&self) -> Result<Listing, String> {
        let printed = self.run(&["models", "--json"])?;
        serde_json::from_str(&printed).map_err(|error| format!("tx neywa models: {error}"))
    }

    /// `request`, done beside the screen: its outcome arrives when the command ends.
    fn start(&self, request: Request) -> Receiver<Result<String, String>> {
        let (sender, receiver) = mpsc::channel();
        let engine = self.clone();
        thread::spawn(move || {
            let outcome = match &request {
                Request::Load(model) => engine.run(&["load", model]),
                Request::Unload => engine.run(&["unload"]),
            };
            let _ = sender.send(outcome);
        });
        receiver
    }
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    engine: &Engine,
    app: &mut App,
) -> io::Result<()> {
    let mut job: Option<Receiver<Result<String, String>>> = None;
    let mut idle_polls = 0;
    loop {
        terminal.draw(|frame| draw(frame, app))?;
        let mut refresh = false;
        if event::poll(POLL_INTERVAL)? {
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            match app.press(key) {
                Outcome::Quit => return Ok(()),
                Outcome::Nothing => {}
                Outcome::Refresh => {
                    app.status = None;
                    refresh = true;
                }
                Outcome::Run(request) => {
                    app.status = None;
                    app.busy = Some(match &request {
                        Request::Load(model) => format!("loading {model}"),
                        Request::Unload => "unloading".to_owned(),
                    });
                    job = Some(engine.start(request));
                }
            }
        } else {
            idle_polls += 1;
            // A load is followed as it goes; otherwise the server is read now and then.
            refresh = job.is_some() || idle_polls >= IDLE_POLLS;
        }
        if let Some(receiver) = &job {
            match receiver.try_recv() {
                Ok(outcome) => {
                    app.status = Some(outcome.unwrap_or_else(|complaint| complaint));
                    app.busy = None;
                    job = None;
                    refresh = true;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    app.busy = None;
                    job = None;
                }
            }
        }
        if refresh {
            idle_polls = 0;
            app.show(engine.listing());
        }
    }
}

fn draw(frame: &mut Frame<'_>, app: &App) {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let message = app
        .confirm
        .as_ref()
        .map(|(question, _)| question.clone())
        .or_else(|| app.status.clone());
    let [header, middle, message_area, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Fill(1),
        Constraint::Length(if message.is_some() { 3 } else { 0 }),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    match &app.listing {
        Err(complaint) => {
            frame.render_widget(Line::styled("no models to show", dim), header);
            frame.render_widget(
                Paragraph::new(complaint.as_str()).wrap(Wrap { trim: true }),
                middle,
            );
        }
        Ok(listing) => {
            let doing = match (&app.busy, &listing.loading) {
                (_, Some(loading)) => {
                    let model = loading.model.as_deref().unwrap_or("a model");
                    Some(match loading.percent {
                        Some(percent) => format!("loading {model} {percent:.0}%"),
                        None => format!("loading {model}"),
                    })
                }
                (Some(busy), None) => Some(busy.clone()),
                (None, None) => None,
            };
            let mut title = vec![Span::styled(
                listing.base_url.as_str(),
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )];
            if let Some(doing) = doing {
                title.push(Span::styled(
                    format!("  {doing}…"),
                    Style::new().fg(Color::Yellow),
                ));
            }
            frame.render_widget(Line::from(title), header);

            let width = listing
                .models
                .iter()
                .map(|model| model.id.chars().count())
                .max()
                .unwrap_or(0);
            let rows: Vec<ListItem<'_>> = listing
                .models
                .iter()
                .map(|model| {
                    let mut notes = Vec::new();
                    if model.loaded {
                        notes.push("loaded".to_owned());
                    }
                    notes.extend(model.kind.clone().filter(|kind| kind != TEXT_KIND));
                    if !model.agents.is_empty() {
                        notes.push(model.agents.join(", "));
                    }
                    let mark = if model.loaded { "●" } else { " " };
                    ListItem::new(Line::from(vec![
                        Span::styled(format!(" {mark} "), Style::new().fg(Color::Green)),
                        Span::raw(format!("{:<width$}  ", model.id)),
                        Span::styled(notes.join(" · "), dim),
                    ]))
                })
                .collect();
            let mut state = ListState::default().with_selected(Some(app.selected));
            frame.render_stateful_widget(
                List::new(rows).highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
                middle,
                &mut state,
            );
        }
    }

    if let Some(message) = message {
        frame.render_widget(
            Paragraph::new(message)
                .style(Style::new().fg(Color::Yellow))
                .wrap(Wrap { trim: true }),
            message_area,
        );
    }
    let hint = if app.confirm.is_some() {
        "y yes · any other key no"
    } else if app.busy.is_some() {
        "the server is working · q leave it to it"
    } else {
        "enter load · u unload all · r read again · q quit"
    };
    frame.render_widget(Line::styled(hint, dim), footer);
}

/// Opens `tx tune models` in a popup on `client`.
fn open_popup(core: &TxCore, client: &str) -> Result<i32, VerbError> {
    let mut parts = vec![shell_quote(&tx_core::sdk::tx_bin().to_string_lossy())];
    for argument in core.config().cli_arguments() {
        parts.push(shell_quote(&argument));
    }
    parts.extend(["tune".to_owned(), "models".to_owned()]);
    let title = tx_client::theme::popup_title("models");
    Ui::from_core(core)
        .run(&[
            "display-popup",
            "-c",
            client,
            "-E",
            "-w",
            POPUP_COLUMNS,
            "-h",
            POPUP_ROWS,
            "-x",
            "C",
            "-y",
            "C",
            "-T",
            &title,
            &parts.join(" "),
        ])
        .map_err(|error| VerbError::Failed(error.to_string()))?;
    Ok(0)
}

/// `tx tune models [--server URL]`, and `tx tune models --open <client>` (`keys.models`).
pub fn run(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let server = match argv {
        [] => None,
        [flag, client] if flag == "--open" => return open_popup(core, client),
        [flag, server] if flag == "--server" => Some(server.clone()),
        _ => {
            let _ = io.stderr.write_all(USAGE.as_bytes());
            return Ok(2);
        }
    };
    let engine = Engine {
        binary: tx_core::sdk::tx_bin(),
        arguments: core.config().cli_arguments(),
        server,
    };
    let mut app = App::new(engine.listing());
    let mut terminal =
        ratatui::try_init().map_err(|error| VerbError::Failed(format!("terminal: {error}")))?;
    let outcome = event_loop(&mut terminal, &engine, &mut app);
    ratatui::restore();
    outcome.map_err(|error| VerbError::Failed(error.to_string()))?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;

    fn model(id: &str, loaded: bool, kind: Option<&str>, agents: &[&str]) -> Model {
        Model {
            id: id.to_owned(),
            loaded,
            kind: kind.map(str::to_owned),
            agents: agents.iter().map(|agent| (*agent).to_owned()).collect(),
        }
    }

    fn listing(agents_on_held: &[&str]) -> Listing {
        Listing {
            base_url: "http://127.0.0.1:8095".to_owned(),
            loading: None,
            models: vec![
                model("org/speech", true, Some("audio_stt"), &[]),
                model("org/qwen4", true, Some("text_generation"), agents_on_held),
                model("org/qwen3", false, None, &[]),
            ],
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn screen(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(96, 12)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            let mut row = String::new();
            for x in 0..buffer.area.width {
                row.push_str(buffer[(x, y)].symbol());
            }
            text.push_str(row.trim_end());
            text.push('\n');
        }
        text
    }

    #[test]
    fn the_menu_lists_the_models_and_marks_the_ones_in_memory() {
        let app = App::new(Ok(listing(&["coder", "helper"])));
        assert_eq!(
            screen(&app),
            "http://127.0.0.1:8095\n\
             \n\
             \u{20}● org/speech  loaded · audio_stt\n\
             \u{20}● org/qwen4   loaded · coder, helper\n\
             \u{20}  org/qwen3\n\
             \n\n\n\n\n\n\
             enter load · u unload all · r read again · q quit\n"
        );

        let mut loading = listing(&[]);
        loading.loading = Some(Loading {
            model: Some("org/qwen3".to_owned()),
            percent: Some(42.0),
        });
        let mut app = App::new(Ok(loading));
        app.busy = Some("loading org/qwen3".to_owned());
        let shown = screen(&app);
        assert!(
            shown.starts_with("http://127.0.0.1:8095  loading org/qwen3 42%…\n"),
            "{shown}"
        );
        assert!(
            shown.ends_with("the server is working · q leave it to it\n"),
            "{shown}"
        );

        let shown = screen(&App::new(Err(
            "neywa: no model server at http://x".to_owned()
        )));
        assert!(
            shown.contains("neywa: no model server at http://x"),
            "{shown}"
        );
    }

    #[test]
    fn enter_loads_the_selected_model_and_asks_first_when_agents_are_on_the_one_held() {
        // Nobody is on the model in memory: the other is loaded at once.
        let mut app = App::new(Ok(listing(&[])));
        assert_eq!(app.press(key(KeyCode::Enter)), Outcome::Nothing);
        assert_eq!(
            app.status.as_deref(),
            Some("org/speech is in memory already")
        );
        app.press(key(KeyCode::Char('j')));
        app.press(key(KeyCode::Char('j')));
        app.press(key(KeyCode::Char('j')));
        assert_eq!(app.selected, 2, "the last row is where down stops");
        assert_eq!(
            app.press(key(KeyCode::Enter)),
            Outcome::Run(Request::Load("org/qwen3".to_owned()))
        );

        // An agent is on it: the menu says so and waits for a y.
        let mut app = App::new(Ok(listing(&["coder"])));
        app.selected = 2;
        assert_eq!(app.press(key(KeyCode::Enter)), Outcome::Nothing);
        assert_eq!(
            app.confirm.as_ref().map(|(question, _)| question.as_str()),
            Some(
                "coder is on org/qwen4, and the next turn there loads it back. \
                 Load org/qwen3 all the same? y / n"
            )
        );
        assert!(screen(&app).ends_with("y yes · any other key no\n"));
        assert_eq!(app.press(key(KeyCode::Char('n'))), Outcome::Nothing);
        assert_eq!(
            (app.confirm.is_none(), app.status.as_deref()),
            (true, Some("left as it is"))
        );
        app.press(key(KeyCode::Enter));
        assert_eq!(
            app.press(key(KeyCode::Char('y'))),
            Outcome::Run(Request::Load("org/qwen3".to_owned()))
        );
    }

    #[test]
    fn unloading_is_asked_about_and_a_busy_menu_only_lets_you_leave() {
        let mut app = App::new(Ok(listing(&[])));
        assert_eq!(app.press(key(KeyCode::Char('u'))), Outcome::Nothing);
        assert_eq!(
            app.press(key(KeyCode::Char('y'))),
            Outcome::Run(Request::Unload)
        );

        let mut empty = listing(&[]);
        for model in &mut empty.models {
            model.loaded = false;
        }
        let mut app = App::new(Ok(empty));
        assert_eq!(app.press(key(KeyCode::Char('u'))), Outcome::Nothing);
        assert_eq!(app.status.as_deref(), Some("the server holds no model"));

        app.busy = Some("loading org/qwen3".to_owned());
        assert_eq!(app.press(key(KeyCode::Enter)), Outcome::Nothing);
        assert_eq!(app.press(key(KeyCode::Char('r'))), Outcome::Nothing);
        assert_eq!(app.press(key(KeyCode::Char('q'))), Outcome::Quit);
        assert_eq!(app.press(key(KeyCode::Char('r'))), Outcome::Nothing);

        // A server that went away mid-look: the selection stays inside what is left.
        let mut app = App::new(Ok(listing(&[])));
        app.selected = 2;
        app.show(Err("gone".to_owned()));
        assert_eq!(app.selected, 0);
    }
}
