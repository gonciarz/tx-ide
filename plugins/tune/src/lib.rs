//! tx-core plugin `tune`: see what shapes an agent, and switch named things on and off. One
//! verb; every subcommand but the screen has `--json`, for the tx-assistant:
//!
//! - `tx tune probe <definition>` ([`probe`]): starts the engine as tx would for that definition,
//!   against a stand-in endpoint that records the requests and answers with a stub, and prints
//!   what is sent, part by part. No model, no cost.
//! - `tx tune diagnose <agent>` ([`diagnose`]): reads a real agent's session and says how large
//!   its prompts grew, how much came from cache, how long steps took, how much was thinking, and
//!   whether a step ended with nothing done.
//! - `tx tune ls | set | apply | discard` ([`toggles`]): the named toggles of one agent or one
//!   definition, with where each value comes from and, measured on request, what it costs.
//! - `tx tune stats` ([`stats`]): how the model servers of the running agents are doing right
//!   now, also as the segment the status line shows.
//! - `tx tune models` ([`models`]): a menu over what a model server holds, to load a model or
//!   unload them all; the commands under it are the `neywa` engine's.
//! - `tx tune ui <agent>` ([`screen`]): the same as a screen.

pub mod diagnose;
pub mod models;
pub mod output;
pub mod probe;
pub mod screen;
pub mod stats;
pub mod toggles;

use std::sync::Arc;

use tx_core::{Plugin, PluginError, Registry, TxCore, Verb, VerbError, VerbIo};

pub const PLUGIN_ID: &str = "tune";

const USAGE: &str = "usage: tx tune probe <definition> [--engine KIND] [--model MODEL] [--effort EFFORT] [--json]\n       tx tune diagnose <agent> [--json]\n       tx tune ls <agent> | --definition <name> [--measure] [--json]\n       tx tune set <agent> | --definition <name> <toggle> on|off [--json]\n       tx tune apply | discard <agent> | --definition <name> [--json]\n       tx tune stats [--json | --status | --line <agent>]\n       tx tune models [--server URL]\n       tx tune ui <agent>\n";

#[derive(Clone, Copy, Debug, Default)]
pub struct TunePlugin;

impl Plugin for TunePlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, r: &mut Registry) -> Result<(), PluginError> {
        r.verb(Arc::new(Tune));
        Ok(())
    }
}

pub struct Tune;

impl Verb for Tune {
    fn name(&self) -> &'static str {
        "tune"
    }

    fn usage(&self) -> &'static str {
        "tune probe <definition> | diagnose <agent> | ls | set | apply | discard | stats | models | ui   what shapes an agent: measure it, and switch named things on and off"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        match argv.split_first() {
            Some((subcommand, rest)) if subcommand == "probe" => probe::run(core, io, rest),
            Some((subcommand, rest)) if subcommand == "diagnose" => diagnose::run(core, io, rest),
            Some((subcommand, rest)) if subcommand == "stats" => stats::run(core, io, rest),
            Some((subcommand, rest)) if subcommand == "models" => models::run(core, io, rest),
            Some((subcommand, rest)) if subcommand == "ui" => screen::run(core, io, rest),
            Some((subcommand, rest))
                if ["ls", "set", "apply", "discard"].contains(&subcommand.as_str()) =>
            {
                toggles::run(core, io, subcommand, rest)
            }
            _ => {
                let _ = io.stderr.write_all(USAGE.as_bytes());
                Ok(2)
            }
        }
    }
}
