//! `tx timeline` (the swimlane TUI, `--snapshot`, `health`), `_timeline-resident` (the TUI a
//! popup attaches to), `_timeline-open` (prefix+T: the popup on the client the key was pressed
//! on), `_timeline-attach` (inside the popup: start or attach the resident, then show what a
//! pick asked for) and `_timeline-json` (the payload as the artifact-browser's `/api/timeline` JSON, for parity
//! diffs against main's `tx _timeline-json`).

use std::fs::OpenOptions;
use std::io::Write;
use std::process::Stdio;
use std::sync::Arc;

use serde_json::Value;
use tx_client::settings::Values;
use tx_client::show::Show;
use tx_client::tmux::{Ui, shell_quote};
use tx_client::views::{self, ViewKind, ViewRequest};
use tx_core::{TxCore, Verb, VerbError, VerbIo};

use crate::focus;
use crate::identity::IdentityStore;
use crate::model::{Builder, DEFAULT_DAYS, load_sessions};
use crate::peek;
use crate::{PLUGIN_ID, run};

pub const RESIDENT_VERB: &str = "_timeline-resident";
const ATTACH_VERB: &str = "_timeline-attach";
/// The tmux session (a view, not a record) hosting the resident timeline.
pub const POPUP_SESSION: &str = "tx-timeline";
const POPUP_LOCK: &str = "popup.lock";
const DEFAULT_SNAPSHOT_COLUMNS: u16 = 120;
const DEFAULT_SNAPSHOT_ROWS: u16 = 40;
const POPUP_COLUMNS: &str = "118";
const POPUP_ROWS: &str = "30";

const USAGE: &str = "\
usage: tx timeline [--days N] [--last DURATION] [--key NAME] [--snapshot [--cols N] [--rows N]] [--now EPOCH]
       tx timeline peek [--key NAME] [--open [--detach] [--show focus|open|attach-to|popup]]
       tx timeline health
";
const PEEK_USAGE: &str =
    "usage: tx timeline peek [--key NAME] [--open [--detach] [--show focus|open|attach-to|popup]]\n";
const JSON_USAGE: &str = "usage: tx _timeline-json [--days N] [--now EPOCH] [--extended]\n";

pub fn verbs() -> Vec<Arc<dyn Verb>> {
    vec![
        Arc::new(Timeline { resident: false }),
        Arc::new(Timeline { resident: true }),
        Arc::new(TimelineOpen),
        Arc::new(TimelineAttach),
        Arc::new(TimelineJson),
    ]
}

fn failed(error: impl std::fmt::Display) -> VerbError {
    VerbError::Failed(error.to_string())
}

fn say(out: &mut dyn Write, text: &str) -> Result<(), VerbError> {
    out.write_all(text.as_bytes()).map_err(failed)
}

/// `--last` as minutes: `30m`, `2h`, `90s`, `1d`, `1.5h`, or bare minutes.
pub fn parse_duration_minutes(raw: &str) -> Option<f64> {
    let raw = raw.trim();
    let (number, unit) = match raw.chars().last()? {
        'd' => (&raw[..raw.len() - 1], 1440.0),
        'h' => (&raw[..raw.len() - 1], 60.0),
        'm' => (&raw[..raw.len() - 1], 1.0),
        's' => (&raw[..raw.len() - 1], 1.0 / 60.0),
        _ => (raw, 1.0),
    };
    let value: f64 = number.trim().parse().ok()?;
    (value.is_finite() && value > 0.0).then_some(value * unit)
}

fn positive(raw: &str) -> Option<f64> {
    raw.parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value > 0.0)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    pub days: f64,
    /// `--last`, as given: for this run, it replaces the saved `window` setting.
    pub last: Option<String>,
    pub snapshot: bool,
    pub columns: u16,
    pub rows: u16,
    /// Epoch seconds the view takes as now; the clock unless given (reproducible output).
    pub now: Option<f64>,
    /// Shared focus channel key (`--key NAME`); `None` uses the default channel.
    pub key: Option<String>,
    /// Emit extended remote-sync fields (`work`, `waiting`, `waiting_on`, `metadata`).
    pub extended: bool,
}

/// The flags of `timeline` / `_timeline-resident` / `_timeline-json`; `Err` is the message.
pub fn parse_options(argv: &[String], allowed: &[&str]) -> Result<Options, String> {
    let mut options = Options {
        days: DEFAULT_DAYS,
        last: None,
        snapshot: false,
        columns: DEFAULT_SNAPSHOT_COLUMNS,
        rows: DEFAULT_SNAPSHOT_ROWS,
        now: None,
        key: None,
        extended: false,
    };
    let mut argv = argv.iter();
    while let Some(flag) = argv.next() {
        if !allowed.contains(&flag.as_str()) {
            return Err(format!("unknown argument '{flag}'"));
        }
        if flag == "--snapshot" {
            options.snapshot = true;
            continue;
        }
        if flag == "--extended" {
            options.extended = true;
            continue;
        }
        let value = argv
            .next()
            .ok_or_else(|| format!("argument {flag}: expected a value"))?;
        let bad = |what: &str| format!("argument {flag}: {what}, got '{value}'");
        match flag.as_str() {
            "--days" => {
                options.days = positive(value).ok_or_else(|| bad("invalid positive number"))?
            }
            "--last" => {
                parse_duration_minutes(value)
                    .ok_or_else(|| bad("expected a duration like 30m, 2h or 90s"))?;
                options.last = Some(value.clone());
            }
            "--cols" | "--rows" => {
                let number: i64 = value.parse().map_err(|_| bad("expected an integer"))?;
                if flag == "--cols" {
                    options.columns = number.clamp(20, 1000) as u16;
                } else {
                    options.rows = number.clamp(6, 1000) as u16;
                }
            }
            "--now" => {
                options.now = Some(positive(value).ok_or_else(|| bad("expected epoch seconds"))?)
            }
            "--key" => {
                focus::validate_key(value)?;
                options.key = Some(value.clone());
            }
            _ => unreachable!("allowed flags are matched above"),
        }
    }
    Ok(options)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeekOptions {
    pub key: Option<String>,
    pub open: bool,
    pub detach: bool,
    pub show: Show,
}

pub fn parse_peek_options(argv: &[String]) -> Result<PeekOptions, String> {
    let mut options = PeekOptions {
        key: None,
        open: false,
        detach: false,
        show: Show::Open,
    };
    let mut show_given = false;
    let mut iter = argv.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--open" => options.open = true,
            "--detach" => options.detach = true,
            "--key" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "argument --key: expected a value".to_owned())?;
                focus::validate_key(value)?;
                options.key = Some(value.clone());
            }
            "--show" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "argument --show: expected a value".to_owned())?;
                options.show = Show::parse(value).ok_or_else(|| {
                    format!("argument --show: expected focus, open, attach-to or popup, got '{value}'")
                })?;
                show_given = true;
            }
            _ => return Err(format!("unknown argument '{flag}'")),
        }
    }
    if (options.detach || show_given) && !options.open {
        return Err("--detach and --show require --open".to_owned());
    }
    Ok(options)
}

pub fn builder(core: &TxCore) -> Builder {
    Builder::new(core.config().plugin_data_dir(PLUGIN_ID))
}

struct Timeline {
    resident: bool,
}

impl Verb for Timeline {
    fn name(&self) -> &'static str {
        if self.resident {
            RESIDENT_VERB
        } else {
            "timeline"
        }
    }

    fn usage(&self) -> &'static str {
        if self.resident {
            "_timeline-resident [--last DURATION] [--key NAME]   the popup's resident timeline; q detaches (internal)"
        } else {
            "timeline [--last DURATION] [--key NAME] [--snapshot] | peek [--key NAME] [--open] | health   swimlanes of session activity (q quits)"
        }
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        if !self.resident && argv.first().map(String::as_str) == Some("health") {
            if argv.len() > 1 {
                say(io.stderr, USAGE)?;
                return Ok(2);
            }
            return health(core, io);
        }
        if !self.resident && argv.first().map(String::as_str) == Some("peek") {
            let options = match parse_peek_options(&argv[1..]) {
                Ok(options) => options,
                Err(message) => {
                    say(io.stderr, &format!("tx timeline peek: {message}\n{PEEK_USAGE}"))?;
                    return Ok(2);
                }
            };
            if options.open {
                let printed = peek::open_session(
                    core,
                    options.key.as_deref(),
                    options.detach,
                    options.show,
                )
                .map_err(VerbError::Failed)?;
                if let Some(session_name) = printed {
                    writeln!(io.stdout, "{session_name}").map_err(failed)?;
                }
                return Ok(0);
            }
            peek::run(core, options.key.as_deref()).map_err(failed)?;
            return Ok(0);
        }
        let allowed = [
            "--days",
            "--last",
            "--key",
            "--snapshot",
            "--cols",
            "--rows",
            "--now",
        ];
        let options = match parse_options(argv, &allowed) {
            Ok(options) => options,
            Err(message) => {
                say(
                    io.stderr,
                    &format!("tx {}: {message}\n{USAGE}", self.name()),
                )?;
                return Ok(2);
            }
        };
        let mut builder = builder(core);
        let mut flags = Values::new();
        if let Some(last) = options.last {
            flags.insert("window".to_owned(), Value::String(last));
        }
        if options.snapshot {
            let now = options.now.unwrap_or_else(tx_core::events::now);
            let saved = run::store(core).map_err(failed)?.saved().clone();
            let window = run::initial_window(&saved, &flags);
            let days = options.days.max(window / 1440.0);
            let payload = run::payload(core, &mut builder, days, now).map_err(failed)?;
            let identity = IdentityStore::load(
                &core.config().plugin_data_dir(PLUGIN_ID),
                options.key.as_deref(),
            );
            let text = run::snapshot_with_identity(
                payload,
                now,
                saved,
                flags,
                identity,
                options.columns,
                options.rows,
            );
            writeln!(io.stdout, "{text}").map_err(failed)?;
            return Ok(0);
        }
        let resident = self.resident.then_some(POPUP_SESSION);
        run::run(core, builder, options.days, flags, resident, options.key.as_deref())
            .map_err(failed)?;
        Ok(0)
    }
}

/// `<tx> <cli_arguments> <arguments>`, as argv.
fn tx_argv(core: &TxCore, arguments: &[&str]) -> Vec<String> {
    let mut words = vec![tx_core::sdk::tx_bin().to_string_lossy().into_owned()];
    words.extend(core.config().cli_arguments().iter().cloned());
    words.extend(arguments.iter().map(|word| (*word).to_owned()));
    words
}

/// `<tx> <cli_arguments> <arguments>`, as one shell command.
fn tx_command(core: &TxCore, arguments: &[&str]) -> String {
    tx_argv(core, arguments)
        .iter()
        .map(|word| shell_quote(word))
        .collect::<Vec<_>>()
        .join(" ")
}

const BUILD_OPTION: &str = "@tx_timeline_build";

fn build_stamp() -> String {
    let Ok(exe) = std::env::current_exe() else {
        return String::new();
    };
    let Ok(meta) = std::fs::metadata(exe) else {
        return String::new();
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs());
    format!("{}:{modified}", meta.len())
}

/// Starts the resident view unless it is running with the current binary, and sizes its window to
/// the popup's inside on every attach (a resident started by an older build keeps a stale size
/// otherwise). Callers hold the popup lock.
fn ensure_resident(core: &TxCore, ui: &Ui) -> Result<(), VerbError> {
    let stamp = build_stamp();
    if ui.has_session(POPUP_SESSION)
        && ui.session_option(POPUP_SESSION, BUILD_OPTION).as_deref() != Some(stamp.as_str())
    {
        let _ = views::close(ui, POPUP_SESSION);
    }
    if !ui.has_session(POPUP_SESSION) {
        let argv = tx_argv(core, &[RESIDENT_VERB]);
        views::open(
            ui,
            &ViewRequest {
                name: POPUP_SESSION,
                kind: ViewKind::Timeline,
                program: &argv[0],
                arguments: &argv[1..],
                working_directory: &core.config().directories.data,
                tags: &[],
                parent_id: None,
                bound: None,
            },
        )
        .map_err(failed)?;
        for (option, value) in [("status", "off"), (BUILD_OPTION, stamp.as_str())] {
            ui.set_session_option(POPUP_SESSION, option, value)
                .map_err(failed)?;
        }
    }
    // The attaching terminal is the popup interior, already minus its border.
    ui.run(&[
        "set-option",
        "-w",
        "-t",
        &format!("={POPUP_SESSION}:"),
        "window-size",
        "latest",
    ])
    .map_err(failed)?;
    Ok(())
}

/// `_timeline-open <pane> <client>`: prefix+T. The popup cannot expand formats in its command,
/// so the bind runs this through `run-shell`, which hands over the pane the key was pressed in
/// and the client it was pressed on.
struct TimelineOpen;

impl Verb for TimelineOpen {
    fn name(&self) -> &'static str {
        "_timeline-open"
    }

    fn usage(&self) -> &'static str {
        "_timeline-open <pane> <client>   prefix+T: the resident timeline in a popup (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let [pane, client] = argv else {
            say(io.stderr, "usage: tx _timeline-open <pane> <client>\n")?;
            return Ok(2);
        };
        let command = tx_command(core, &[ATTACH_VERB, pane, client]);
        // the mark, then the name without the `·` the shared popup title puts between them
        let title = "#[#{@tx-accent-style}] #{@tx-mark}#[default] Timeline ";
        Ui::from_core(core)
            .popup(
                client,
                POPUP_COLUMNS,
                POPUP_ROWS,
                "1",
                &["-E", "-T", title, &command],
            )
            .map_err(failed)?;
        Ok(0)
    }
}

/// The popup is a client of a persistent resident timeline, so closing it keeps the cache warm.
/// A pick in the resident (f / a / p) is shown once the attach returns, through tx-client
/// ([`Ui::show_session`], safe from inside this popup). `<pane> <client>` are where prefix+T
/// was pressed. Without them (the home TUI's popup) the client is the caller's and attach-to
/// starts on whatever pane is active: from inside a popup tmux cannot tell which pane it covers.
struct TimelineAttach;

impl Verb for TimelineAttach {
    fn name(&self) -> &'static str {
        ATTACH_VERB
    }

    fn usage(&self) -> &'static str {
        "_timeline-attach [<pane> <client>]   start or attach the resident timeline; q detaches (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let (pane, client) = match argv {
            [] => (None, None),
            [pane, client] => (Some(pane.as_str()), Some(client.clone())),
            _ => {
                say(io.stderr, "usage: tx _timeline-attach [<pane> <client>]\n")?;
                return Ok(2);
            }
        };
        let ui = Ui::from_core(core);
        let dir = core.config().plugin_data_dir(PLUGIN_ID);
        tx_chat::ensure_dir(&dir).map_err(|error| failed(format!("{}: {error}", dir.display())))?;
        // Two clients opening at once must reuse the same session.
        let lock_path = dir.join(POPUP_LOCK);
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|error| failed(format!("{}: {error}", lock_path.display())))?;
        lock.lock().map_err(failed)?;
        ensure_resident(core, &ui)?;
        drop(lock);
        let attached_client = client
            .clone()
            .or_else(|| ui.display_message("#{client_name}", None));
        let target_session = format!("={POPUP_SESSION}:");
        match attached_client.as_deref() {
            Some(attached_client) => {
                let _ = ui.set_session_option(POPUP_SESSION, run::CLIENT_OPTION, attached_client);
            }
            None => {
                ui.quiet(&[
                    "set-option",
                    "-u",
                    "-t",
                    &target_session,
                    run::CLIENT_OPTION,
                ]);
            }
        }
        match pane {
            Some(pane) => {
                let _ = ui.set_session_option(POPUP_SESSION, run::PANE_OPTION, pane);
            }
            None => {
                ui.quiet(&["set-option", "-u", "-t", &target_session, run::PANE_OPTION]);
            }
        }
        let status = ui
            .command(&["attach-session", "-t", &format!("={POPUP_SESSION}")])
            .stdin(Stdio::inherit())
            .env_remove("TMUX")
            .status()
            .map_err(failed)?;
        // The popup is gone: a resident viewed elsewhere shows its picks itself.
        for option in [run::CLIENT_OPTION, run::PANE_OPTION] {
            ui.quiet(&["set-option", "-u", "-t", &target_session, option]);
        }
        // A pick in the resident left `<mode> <name>` behind and detached us.
        if let Some(pick) = ui.session_option(POPUP_SESSION, run::GOTO_OPTION) {
            ui.quiet(&["set-option", "-u", "-t", &target_session, run::GOTO_OPTION]);
            let (show, name) = pick
                .split_once(' ')
                .ok_or_else(|| failed(format!("{}: {pick:?}", run::GOTO_OPTION)))?;
            let client = attached_client.ok_or_else(|| failed("not inside tmux"))?;
            let show = Show::parse(show)
                .ok_or_else(|| failed(format!("{}: {pick:?}", run::GOTO_OPTION)))?;
            let target_session = if tx_client::remote::split_target(name).is_some() {
                match tx_client::remote::ensure_proxy(core, &ui, name) {
                    Ok(session) => session,
                    Err(reason) => {
                        ui.display_status(&client, &format!("timeline: {name}: {reason}"));
                        return Ok(1);
                    }
                }
            } else {
                name.to_owned()
            };
            if let Err(reason) = ui.show_session(&client, show, &target_session, pane) {
                ui.display_status(&client, &format!("timeline: {name}: {reason}"));
            }
        }
        Ok(status.code().unwrap_or(1))
    }
}

struct TimelineJson;

impl Verb for TimelineJson {
    fn name(&self) -> &'static str {
        "_timeline-json"
    }

    fn usage(&self) -> &'static str {
        "_timeline-json [--days N]   the timeline payload as /api/timeline JSON (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let options = match parse_options(argv, &["--days", "--now", "--extended"]) {
            Ok(options) => options,
            Err(message) => {
                say(
                    io.stderr,
                    &format!("tx _timeline-json: {message}\n{JSON_USAGE}"),
                )?;
                return Ok(2);
            }
        };
        let now = options.now.unwrap_or_else(tx_core::events::now);
        let payload = run::local_payload(core, &mut builder(core), options.days, now).map_err(failed)?;
        let json_payload = if options.extended {
            payload.to_remote_json()
        } else {
            payload.to_json()
        };
        let text = if options.extended {
            serde_json::to_string(&json_payload).map_err(failed)?
        } else {
            serde_json::to_string_pretty(&json_payload).map_err(failed)?
        };
        writeln!(io.stdout, "{text}").map_err(failed)?;
        Ok(0)
    }
}

/// One line per agent record: what the timeline can read for it. A conversation core cannot
/// ask the engine for (its engine not registered) is reported (exit 1) but never stops the view.
fn health(core: &TxCore, io: &mut VerbIo<'_>) -> Result<i32, VerbError> {
    let sessions = load_sessions(core)?;
    let mut problems = 0;
    for session in &sessions {
        let mut notes = Vec::new();
        let (found, known) = match core.conversation(&session.id) {
            Ok(Some(conversation)) if conversation.transcript_path.is_file() => (1, 1),
            Ok(Some(_)) => {
                notes.push("transcript missing".to_owned());
                (0, 1)
            }
            Ok(None) => (0, 0),
            Err(error) => {
                problems += 1;
                notes.push(format!("conversation: {error}"));
                (0, 0)
            }
        };
        let notes = if notes.is_empty() {
            "ok".to_owned()
        } else {
            notes.join("; ")
        };
        writeln!(
            io.stdout,
            "{}\t{}\t{found}/{known} transcripts\t{notes}",
            session.name,
            session.state.as_str()
        )
        .map_err(failed)?;
    }
    Ok(i32::from(problems > 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    const ALL: [&str; 6] = [
        "--days",
        "--last",
        "--snapshot",
        "--cols",
        "--rows",
        "--now",
    ];

    #[test]
    fn durations() {
        assert_eq!(parse_duration_minutes("30m"), Some(30.0));
        assert_eq!(parse_duration_minutes("2h"), Some(120.0));
        assert_eq!(parse_duration_minutes("90s"), Some(1.5));
        assert_eq!(parse_duration_minutes("1d"), Some(1440.0));
        assert_eq!(parse_duration_minutes("45"), Some(45.0));
        assert_eq!(parse_duration_minutes("1.5h"), Some(90.0));
        assert_eq!(parse_duration_minutes("soon"), None);
        assert_eq!(parse_duration_minutes("-5m"), None);
    }

    #[test]
    fn options_default_and_parse() {
        let options = parse_options(&[], &ALL).unwrap();
        assert_eq!(options.days, 14.0);
        assert_eq!(options.last, None);
        assert!(!options.snapshot);
        let options = parse_options(
            &argv(&[
                "--days",
                "2.5",
                "--last",
                "2h",
                "--snapshot",
                "--cols",
                "5",
                "--now",
                "9",
            ]),
            &ALL,
        )
        .unwrap();
        assert_eq!(
            (
                options.days,
                options.last.as_deref(),
                options.snapshot,
                options.columns,
                options.now
            ),
            (2.5, Some("2h"), true, 20, Some(9.0))
        );
    }

    #[test]
    fn options_reject_garbage() {
        for bad in [
            &["--days", "x"][..],
            &["--days", "-1"],
            &["--last", "soon"],
            &["--cols"],
            &["--bogus"],
        ] {
            assert!(parse_options(&argv(bad), &ALL).is_err(), "{bad:?}");
        }
        assert!(parse_options(&argv(&["--snapshot"]), &["--days"]).is_err());
    }
}
