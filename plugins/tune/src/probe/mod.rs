//! `tx tune probe <definition>`: what the engine sends for a definition, part by part.
//!
//! The engine is started as tx would start it for that definition ([`launch`]), in a private
//! tmux server ([`session`]), with its model server replaced by a stand-in that records every
//! request and answers with a stub ([`recorder`], [`anthropic`]). No model runs and nothing of
//! the operator's is touched: the agent is never stored, its working directory and the engine's
//! configuration are temporary, and no hook is wired.
//!
//! Only [`anthropic`] knows a protocol. An engine that speaks another one needs its own module
//! with the same three functions, and its kind in [`run`].

pub mod anthropic;
pub mod launch;
pub mod recorder;
pub mod report;
pub mod session;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tx_core::engine::EngineKind;
use tx_core::{CoreError, TxCore, VerbError, VerbIo};

use crate::output;
use launch::{Choice, READABLE_FILE};
use recorder::Recorder;
use report::Report;
use session::Session;

const USAGE: &str = "usage: tx tune probe <definition> [--engine KIND] [--model MODEL] [--effort EFFORT] [--json]\n";
/// How long the engine has to finish the stubbed turn. It takes a few seconds.
const TIMEOUT: Duration = Duration::from_secs(60);
/// With the turn over, how long without a request means the engine has nothing more to send.
const QUIET: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(50);
/// The caller's variables a program needs to run at all. Nothing else of the caller's
/// environment reaches the engine: the caller is often an agent itself, and what its own engine
/// exported would change what the probed one sends.
const INHERITED: [&str; 8] = [
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "TERM", "LANG", "TMPDIR",
];

/// The state of the stubbed conversation, kept between the requests of one probe.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Exchange {
    /// The tool the stub had the engine call, once it has: what makes the second step.
    pub tool_called: Option<String>,
    /// The stub has given the agent's task its final answer.
    pub turn_ended: bool,
}

fn parse(argv: &[String]) -> Result<(Choice, bool), String> {
    let (mut choice, mut json, mut definition) = (Choice::default(), false, None);
    let mut words = argv.iter();
    while let Some(word) = words.next() {
        let mut value = || {
            words
                .next()
                .cloned()
                .ok_or_else(|| format!("{word} needs a value"))
        };
        match word.as_str() {
            "--json" => json = true,
            "--engine" => {
                let kind = value()?;
                let kind = kind
                    .parse::<EngineKind>()
                    .map_err(|_| format!("--engine: not an engine kind: {kind}"))?;
                choice.engine = Some(kind);
            }
            "--model" => choice.model = Some(value()?),
            "--effort" => choice.effort = Some(value()?),
            flag if flag.starts_with('-') => return Err(format!("unknown flag {flag}")),
            name if definition.is_none() => definition = Some(name.to_owned()),
            extra => return Err(format!("unexpected argument {extra}")),
        }
    }
    choice.definition = definition.ok_or("missing <definition>")?;
    Ok((choice, json))
}

fn failed(error: impl std::fmt::Display) -> VerbError {
    VerbError::Failed(format!("tune probe: {error}"))
}

/// Waits until the stubbed turn is over and the engine has gone quiet, or has exited. An engine
/// that does not get there is an error that shows what its screen last said.
fn wait(
    recorder: &Recorder,
    session: &Session,
    exchange: &Mutex<Exchange>,
) -> Result<(), VerbError> {
    let started = Instant::now();
    loop {
        // Exited first: the engine's last request is answered, and the turn marked over, before
        // the engine can exit, so a turn seen not over after an exit really was not.
        let exited = session.exited();
        let turn_ended = exchange.lock().unwrap().turn_ended;
        let quiet = recorder.quiet_for().is_some_and(|quiet| quiet >= QUIET);
        if turn_ended && (quiet || exited) {
            return Ok(());
        }
        if exited || started.elapsed() >= TIMEOUT {
            let reason = if exited {
                "exited before its turn ended"
            } else {
                "did not finish its turn in time"
            };
            return Err(failed(format!(
                "the engine {reason}; its screen:\n{}",
                session.screen()
            )));
        }
        std::thread::sleep(POLL);
    }
}

pub fn run(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let (choice, json) = match parse(argv) {
        Ok(parsed) => parsed,
        Err(message) => {
            let _ = write!(io.stderr, "tx tune probe: {message}\n{USAGE}");
            return Ok(2);
        }
    };
    let report = probe(core, &choice)?;
    if json {
        output::json(io, &report)?;
    } else {
        output::text(io, &report::render(&report))?;
    }
    Ok(0)
}

/// Probes `choice`: what its engine sends, as a report.
pub fn probe(core: &TxCore, choice: &Choice) -> Result<Report, VerbError> {
    // Before anything is started: the engine is asked for its plan only if it can be probed.
    let engine = choice.engine.unwrap_or(core.config().agent_defaults.engine);
    if !anthropic::speaks(engine) {
        return Err(failed(format!("no stand-in for engine {engine} yet")));
    }
    let scratch = tempfile::Builder::new()
        .prefix("tx-tune-probe")
        .tempdir()
        .map_err(failed)?;
    let launch = launch::plan(core, choice, scratch.path())?;
    if !tx_core::program::resolves(&launch.plan.program, &launch.working_directory) {
        return Err(CoreError::ProgramNotFound {
            engine: launch.engine,
            program: launch.plan.program,
        }
        .into());
    }

    let exchange = Arc::new(Mutex::new(Exchange::default()));
    let recorder = Recorder::start(Box::new({
        let exchange = Arc::clone(&exchange);
        let readable_file = launch.working_directory.join(READABLE_FILE);
        move |request| anthropic::answer(request, &readable_file, &mut exchange.lock().unwrap())
    }))
    .map_err(failed)?;

    // As core builds a session's environment, each layer over the one before: tx's own
    // directories, `config.yaml`'s, the definition's, what its MCP servers name, the engine's plan.
    // The stand-in's redirect goes last, so nothing can point the engine at a real server.
    let configuration = core.config();
    let mut environment: Vec<(String, String)> = INHERITED
        .into_iter()
        .filter_map(|name| Some((name.to_owned(), std::env::var(name).ok()?)))
        .collect();
    for (key, directory) in configuration.directories.environment() {
        environment.push((key.to_owned(), directory.to_string_lossy().into_owned()));
    }
    let redirect = anthropic::redirect(
        recorder.address(),
        scratch.path(),
        &launch.working_directory,
    )
    .map_err(failed)?;
    for (key, value) in [
        &configuration.env,
        &launch.definition_environment,
        &launch.server_environment,
        &launch.plan.env,
        &redirect,
    ]
    .into_iter()
    .flatten()
    {
        environment.retain(|(name, _)| name != key);
        environment.push((key.clone(), value.clone()));
    }

    let socket = configuration
        .directories
        .run
        .join(format!("tune-probe-{}.sock", std::process::id()));
    let session = Session::start(
        &socket,
        &scratch.path().join("tmux.conf"),
        &launch.working_directory,
        &launch.plan.program,
        &launch.plan.args,
        &environment,
    )
    .map_err(failed)?;
    let waited = wait(&recorder, &session, &exchange);
    drop(session);
    waited?;

    let mut notes = vec![
        "probed on a fresh engine configuration: what the operator's own account or settings \
         add to a real agent is not in these figures"
            .to_owned(),
    ];
    if exchange.lock().unwrap().tool_called.is_none() {
        notes.push(
            "one step only: the definition offers no tool the stub could safely call".to_owned(),
        );
    }
    let served = recorder.served();
    Ok(report::build(
        &choice.definition,
        launch.engine.as_str(),
        launch.effort,
        served.iter().map(|(request, status)| {
            let split = anthropic::split(request, &launch.profile_text);
            (request, *status, split)
        }),
        notes,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str) -> Result<(Choice, bool), String> {
        let words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        parse(&words)
    }

    #[test]
    fn the_arguments_are_a_definition_and_what_tx_create_takes() {
        let choice = Choice {
            definition: "developer".to_owned(),
            engine: Some(EngineKind::CLAUDE),
            model: Some("fable".to_owned()),
            effort: Some("2".to_owned()),
            ..Choice::default()
        };
        assert_eq!(
            parsed("developer --engine claude --model fable --effort 2 --json"),
            Ok((choice, true))
        );
        for (line, message) in [
            ("--json", "missing <definition>"),
            ("developer qa", "unexpected argument qa"),
            ("developer --loud", "unknown flag --loud"),
            ("developer --model", "--model needs a value"),
            (
                "developer --engine Not/One",
                "--engine: not an engine kind: Not/One",
            ),
        ] {
            assert_eq!(parsed(line).unwrap_err(), message, "{line}");
        }
    }
}
