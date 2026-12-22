//! The `neywa` verb, and `tx neywa models | load | unload`: what a model server holds, changed
//! by hand. Of its other subcommands, `transcribe` and `talk` are [`crate::speech`]'s, and
//! `setup` is [`crate::local`]'s.
//!
//! A server holds one text model at a time, and `prepare` loads the one an agent names. These
//! say what is there before an agent starts, put a model in ahead of time, and free the memory
//! when nobody needs it. They are the engine's own commands, without a screen: the `tune`
//! plugin's menu (`tx tune models`) and the tx-assistant both go through them.
//!
//! - `models` asks the server what it lists (`GET /v1/models`) and what it holds (`GET
//!   /health`), and names the running agents on each model.
//! - `load` is `POST /v1/models/load`: the text model is swapped for the one named; it answers
//!   when the model is in memory.
//! - `unload` is `POST /unload`. The server has no way to drop one model: it drops everything
//!   it holds, the speech models too.

use std::sync::Arc;

use serde::Serialize;
use tx_core::{ListFilter, TxCore, Verb, VerbError, VerbIo};

use crate::ide;
use crate::local;
use crate::speech::{self, Listener};
use crate::{
    BASE_URL_KEY, EXT_KEY, KIND, NeywaAdapter, SERVER_TIMEOUT_SECONDS, ServerHealth, curl_json,
    load_model, served_models, server_health,
};
use tx_engine_claude::MODEL_KEY;

const USAGE: &str = "usage: tx neywa setup\n       tx neywa models [--server URL] [--json]\n       tx neywa load <model> [--server URL]\n       tx neywa unload [--server URL]\n       tx neywa transcribe <audio file> [--server URL]\n       tx neywa talk <pane> <client> | --assistant <client> | --cancel <client>\n";
/// The kind of a model that answers an agent.
const TEXT_KIND: &str = "text_generation";

/// A model the server lists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Model {
    pub id: String,
    /// In memory now.
    pub loaded: bool,
    /// What it is for (`text_generation`, `audio_stt`, …). The server says so of a model it
    /// holds, and of no other.
    pub kind: Option<String>,
    /// The running agents whose model it is.
    pub agents: Vec<String>,
}

/// A load the server is in the middle of.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Loading {
    pub model: Option<String>,
    pub percent: Option<f64>,
}

/// One server's models.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Listing {
    pub base_url: String,
    pub loading: Option<Loading>,
    pub models: Vec<Model>,
}

/// The listing of the server at `base_url`, which lists `served` and says `health` of itself;
/// `wanted` is each running agent on it and its model.
pub fn listing(
    base_url: &str,
    served: Vec<String>,
    health: &ServerHealth,
    wanted: &[(String, String)],
) -> Listing {
    let progress = health.model_load_progress.as_ref();
    let stage = progress.and_then(|progress| progress.stage.as_deref());
    let loading = (health.preload_in_progress == Some(true)
        || stage.is_some_and(|stage| !["ready", "failed", "cancelled"].contains(&stage)))
    .then(|| Loading {
        model: progress.and_then(|progress| progress.model.clone()),
        percent: progress.and_then(|progress| progress.stage_percent),
    });
    let models = served
        .into_iter()
        .map(|id| {
            let slot = health
                .loaded_models
                .iter()
                .find(|(_, entry)| entry.model == id);
            let text = health.loaded_model.as_deref() == Some(id.as_str());
            Model {
                loaded: slot.is_some() || text,
                kind: match slot {
                    Some((name, entry)) => Some(entry.model_kind.clone().unwrap_or(name.clone())),
                    None => text.then(|| TEXT_KIND.to_owned()),
                },
                agents: wanted
                    .iter()
                    .filter(|(_, model)| *model == id)
                    .map(|(agent, _)| agent.clone())
                    .collect(),
                id,
            }
        })
        .collect();
    Listing {
        base_url: base_url.to_owned(),
        loading,
        models,
    }
}

/// The listing as text: the server, then a line per model, the ones in memory marked.
pub fn render(listing: &Listing) -> String {
    let width = listing
        .models
        .iter()
        .map(|model| model.id.chars().count())
        .max()
        .unwrap_or(0);
    let mut text = format!("{}\n", listing.base_url);
    for model in &listing.models {
        let being_loaded = listing
            .loading
            .as_ref()
            .filter(|loading| loading.model.as_deref() == Some(model.id.as_str()));
        let mut notes = Vec::new();
        match being_loaded {
            Some(Loading {
                percent: Some(percent),
                ..
            }) => notes.push(format!("loading {percent:.0}%")),
            Some(_) => notes.push("loading".to_owned()),
            None if model.loaded => notes.push("loaded".to_owned()),
            None => {}
        }
        notes.extend(model.kind.clone().filter(|kind| kind != TEXT_KIND));
        if !model.agents.is_empty() {
            notes.push(model.agents.join(", "));
        }
        let mark = if model.loaded { "●" } else { " " };
        let line = format!("{mark} {:<width$}  {}", model.id, notes.join(" · "));
        text.push_str(line.trim_end());
        text.push('\n');
    }
    text
}

/// `POST <base_url>/unload`: whether the server held anything.
pub fn unload_models(base_url: &str, api_key: &str) -> Result<bool, String> {
    let url = format!("{}/unload", base_url.trim_end_matches('/'));
    let bytes = curl_json("POST", &url, api_key, SERVER_TIMEOUT_SECONDS, None)?;
    let answer: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|error| format!("{url}: {error}"))?;
    Ok(answer["status"] != "no_model_loaded")
}

/// The `neywa` verb.
pub struct Neywa {
    pub adapter: NeywaAdapter,
}

impl Neywa {
    pub fn new(adapter: NeywaAdapter) -> Arc<Self> {
        Arc::new(Self { adapter })
    }

    fn models(&self, core: &TxCore, base_url: &str) -> Result<Listing, VerbError> {
        let failed = |error: tx_core::EngineError| VerbError::Failed(error.to_string());
        let key = &self.adapter.settings.api_key;
        let served = served_models(base_url, key).map_err(failed)?;
        let health = server_health(base_url, key).map_err(failed)?;
        let wanted: Vec<(String, String)> = core
            .list_agents_full(&ListFilter::new().running())?
            .into_iter()
            .filter(|agent| agent.engine.as_str() == KIND.as_str())
            .filter_map(|agent| {
                let data = agent.ext.get(EXT_KEY)?;
                (data[BASE_URL_KEY].as_str()?.trim_end_matches('/') == base_url)
                    .then(|| Some((agent.name.clone(), data[MODEL_KEY].as_str()?.to_owned())))?
            })
            .collect();
        Ok(listing(base_url, served, &health, &wanted))
    }
}

/// `arguments` without `--server URL`, and the address it named.
fn server_flag(arguments: &[String]) -> Option<(Vec<&str>, Option<&str>)> {
    let mut rest = Vec::new();
    let mut server = None;
    let mut words = arguments.iter();
    while let Some(word) = words.next() {
        if word == "--server" {
            server = Some(words.next()?.as_str());
        } else {
            rest.push(word.as_str());
        }
    }
    Some((rest, server))
}

impl Verb for Neywa {
    fn name(&self) -> &'static str {
        "neywa"
    }

    fn usage(&self) -> &'static str {
        "neywa setup | models | load <model> | unload | transcribe <file> | talk   speech turned into text: `setup` installs it; and a model server's models, by hand"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let settings = &self.adapter.settings;
        let address = |server: Option<&str>| {
            server
                .unwrap_or(&settings.base_url)
                .trim_end_matches('/')
                .to_owned()
        };
        let written = |io: &mut VerbIo<'_>, text: String| {
            io.stdout
                .write_all(text.as_bytes())
                .map_err(|error| VerbError::Failed(format!("write: {error}")))
        };
        match server_flag(argv)
            .as_ref()
            .map(|(rest, server)| (&rest[..], *server))
        {
            Some((["models"], server)) => {
                let listing = self.models(core, &address(server))?;
                written(io, render(&listing))?;
            }
            Some((["models", "--json"], server)) => {
                let listing = self.models(core, &address(server))?;
                let rendered = serde_json::to_string_pretty(&listing)
                    .map_err(|error| VerbError::Failed(error.to_string()))?;
                written(io, format!("{rendered}\n"))?;
            }
            Some((["load", requested], server)) => {
                // A name the settings give a model, and the server they give that model.
                let (model, alias) = self
                    .adapter
                    .resolve_model(Some(requested))
                    .expect("a model that is named resolves");
                let base_url = match server {
                    Some(server) => address(Some(server)),
                    None => address(Some(
                        self.adapter.resolve_endpoint(&model, alias.as_deref()),
                    )),
                };
                load_model(&base_url, &settings.api_key, &model)
                    .map_err(|error| VerbError::Failed(error.to_string()))?;
                written(io, format!("loaded {model} on {base_url}\n"))?;
            }
            Some((["unload"], server)) => {
                let base_url = address(server);
                let held = unload_models(&base_url, &settings.api_key).map_err(|detail| {
                    VerbError::Failed(format!("neywa: unload failed at {base_url}: {detail}"))
                })?;
                written(
                    io,
                    match held {
                        true => format!("unloaded every model {base_url} held\n"),
                        false => format!("{base_url} held no model\n"),
                    },
                )?;
            }
            Some((["setup"], None)) => {
                local::setup(&self.adapter, core, io).map_err(VerbError::Failed)?;
            }
            Some((["transcribe", file], server)) => {
                let base_url = address(server);
                let heard = local::wake(core, settings, &base_url)
                    .and_then(|()| local::wait(core, settings, &base_url))
                    .and_then(|()| self.adapter.hear(&base_url, std::path::Path::new(file)))
                    .map_err(VerbError::Failed)?;
                written(io, format!("{heard}\n"))?;
            }
            // A key's: what happened goes to the message line of the terminal it was pressed in.
            Some((["talk", rest @ ..], None)) => {
                let (said, client) = match rest {
                    [pane, client] if !pane.starts_with('-') => (
                        speech::talk(
                            &self.adapter,
                            core,
                            &Listener::Pane((*pane).to_owned()),
                            client,
                        ),
                        client,
                    ),
                    ["--assistant", client] => (
                        speech::talk(&self.adapter, core, &Listener::Assistant, client),
                        client,
                    ),
                    ["--cancel", client] => (Ok(speech::cancel(core)), client),
                    _ => {
                        let _ = io.stderr.write_all(USAGE.as_bytes());
                        return Ok(2);
                    }
                };
                match said {
                    Ok(Some(outcome)) => {
                        if !outcome.seen {
                            ide::tell(core, client, &outcome.said);
                        }
                        written(io, format!("{}\n", outcome.said))?;
                    }
                    // The recording was asked to end: the call that listens says how.
                    Ok(None) => {}
                    Err(complaint) => {
                        ide::tell(core, client, &complaint);
                        return Err(VerbError::Failed(complaint));
                    }
                }
            }
            _ => {
                let _ = io.stderr.write_all(USAGE.as_bytes());
                return Ok(2);
            }
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health(json: &str) -> ServerHealth {
        serde_json::from_str(json).unwrap()
    }

    fn served() -> Vec<String> {
        ["org/speech", "org/qwen4", "org/qwen3"]
            .map(str::to_owned)
            .to_vec()
    }

    #[test]
    fn a_listing_marks_what_is_in_memory_and_names_the_agents_on_each_model() {
        let health = health(
            r#"{"loaded_model":"org/qwen4","preload_in_progress":false,
                "model_load_progress":{"stage":"ready","stage_percent":null,"model":"org/qwen4"},
                "loaded_models":{"stt":{"model":"org/speech","model_kind":"audio_stt"},
                                 "text_generation":{"model":"org/qwen4","model_kind":"text_generation"}}}"#,
        );
        let wanted = [
            ("coder".to_owned(), "org/qwen4".to_owned()),
            ("helper".to_owned(), "org/qwen3".to_owned()),
            ("reviewer".to_owned(), "org/qwen4".to_owned()),
        ];
        let listing = listing("http://server", served(), &health, &wanted);
        assert_eq!(listing.loading, None);
        assert_eq!(
            listing.models,
            [
                Model {
                    id: "org/speech".to_owned(),
                    loaded: true,
                    kind: Some("audio_stt".to_owned()),
                    agents: Vec::new(),
                },
                Model {
                    id: "org/qwen4".to_owned(),
                    loaded: true,
                    kind: Some("text_generation".to_owned()),
                    agents: vec!["coder".to_owned(), "reviewer".to_owned()],
                },
                Model {
                    id: "org/qwen3".to_owned(),
                    loaded: false,
                    kind: None,
                    agents: vec!["helper".to_owned()],
                },
            ]
        );
        assert_eq!(
            render(&listing),
            "http://server\n\
             ● org/speech  loaded · audio_stt\n\
             ● org/qwen4   loaded · coder, reviewer\n\
             \u{20} org/qwen3   helper\n"
        );
    }

    #[test]
    fn a_server_that_names_no_slots_holds_its_text_model_and_a_load_shows_its_progress() {
        // `mlx_vlm server` without Nativ's slots: the text model is all it says.
        let plain = listing(
            "http://server",
            served(),
            &health(r#"{"loaded_model":"org/qwen3"}"#),
            &[],
        );
        assert_eq!(
            render(&plain),
            "http://server\n\u{20} org/speech\n\u{20} org/qwen4\n● org/qwen3   loaded\n"
        );
        assert_eq!(plain.models[2].kind.as_deref(), Some("text_generation"));

        let loading = listing(
            "http://server",
            served(),
            &health(
                r#"{"loaded_model":"org/qwen3","preload_in_progress":true,
                    "model_load_progress":{"stage":"loading","stage_percent":42.0,"model":"org/qwen4"}}"#,
            ),
            &[],
        );
        assert_eq!(
            loading.loading,
            Some(Loading {
                model: Some("org/qwen4".to_owned()),
                percent: Some(42.0),
            })
        );
        assert_eq!(
            render(&loading),
            "http://server\n\u{20} org/speech\n\u{20} org/qwen4   loading 42%\n● org/qwen3   loaded\n"
        );
    }

    #[test]
    fn the_server_flag_is_taken_out_of_the_arguments() {
        let arguments = ["load", "--server", "http://other", "qwen4"].map(str::to_owned);
        assert_eq!(
            server_flag(&arguments),
            Some((vec!["load", "qwen4"], Some("http://other")))
        );
        assert_eq!(
            server_flag(&["unload".to_owned()]),
            Some((vec!["unload"], None))
        );
        assert_eq!(
            server_flag(&["models", "--server"].map(str::to_owned)),
            None
        );
    }
}
