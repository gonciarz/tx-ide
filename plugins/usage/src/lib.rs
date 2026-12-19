//! tx-core plugin `usage`: each engine's usage limits — how much of every window is used and
//! when it resets. Data: [`model`] (the readings and their cache); asking the engines:
//! [`fetch`]; the screen: [`screen`]. `tx usage` runs the screen (`--json` prints the
//! readings); prefix+U (`_usage-open <client>`) runs it in a popup.

pub mod fetch;
pub mod model;
pub mod screen;

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tx_client::tmux::{Ui, shell_quote};
use tx_core::{Plugin, PluginError, Registry, TxCore, Verb, VerbError, VerbIo};

use crate::model::Engine;
use crate::screen::App;

pub const PLUGIN_ID: &str = "usage";
const POPUP_WIDTH: &str = "92";
const POPUP_HEIGHT: &str = "26";

#[derive(Clone, Copy, Debug, Default)]
pub struct UsagePlugin;

impl Plugin for UsagePlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, registry: &mut Registry) -> Result<(), PluginError> {
        registry.verb(Arc::new(UsageVerb));
        registry.verb(Arc::new(UsageOpen));
        Ok(())
    }
}

fn failed(error: impl std::fmt::Display) -> VerbError {
    VerbError::Failed(error.to_string())
}

fn app(core: &TxCore) -> Result<App, VerbError> {
    let directory = core.config().plugin_data_dir(PLUGIN_ID);
    tx_chat::ensure_dir(&directory)
        .map_err(|error| failed(format!("{}: {error}", directory.display())))?;
    Ok(App::new(directory))
}

struct UsageVerb;

impl Verb for UsageVerb {
    fn name(&self) -> &'static str {
        "usage"
    }

    fn usage(&self) -> &'static str {
        "usage [--json]   each engine's usage limits: used and reset per window (q quits)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let json = match argv {
            [] => false,
            [flag] if flag == "--json" => true,
            _ => {
                writeln!(io.stderr, "usage: tx usage [--json]").map_err(failed)?;
                return Ok(2);
            }
        };
        let mut app = app(core)?;
        if !json {
            screen::run(app).map_err(failed)?;
            return Ok(0);
        }
        app.ask(false);
        while !app.asking.is_empty() {
            app.receive(Duration::from_secs(60)).map_err(failed)?;
        }
        let document: serde_json::Map<String, Value> = Engine::ALL
            .iter()
            .map(|engine| (engine.name().to_owned(), app.readings[engine].to_json()))
            .collect();
        writeln!(io.stdout, "{}", Value::Object(document)).map_err(failed)?;
        Ok(0)
    }
}

/// prefix+U: `tx usage` in a popup on `client`.
struct UsageOpen;

impl Verb for UsageOpen {
    fn name(&self) -> &'static str {
        "_usage-open"
    }

    fn usage(&self) -> &'static str {
        "_usage-open <client>   prefix+U: the usage screen in a popup (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let [client] = argv else {
            writeln!(io.stderr, "usage: tx _usage-open <client>").map_err(failed)?;
            return Ok(2);
        };
        let mut words = vec![tx_core::sdk::tx_bin().to_string_lossy().into_owned()];
        words.extend(core.config().cli_arguments().iter().cloned());
        words.push("usage".to_owned());
        let command = words
            .iter()
            .map(|word| shell_quote(word))
            .collect::<Vec<_>>()
            .join(" ");
        Ui::from_core(core)
            .display_popup(client, POPUP_WIDTH, POPUP_HEIGHT, "usage", &command)
            .map_err(failed)?;
        Ok(0)
    }
}
