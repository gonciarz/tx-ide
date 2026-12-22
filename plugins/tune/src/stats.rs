//! `tx tune stats`: how the model servers of the running agents are doing right now.
//!
//! An agent whose engine data names a `base_url` (the `neywa` engine's) runs on a local model
//! server. Such a server says of itself, at `GET /metrics`, how fast its last request was, how
//! much memory it took, what it holds and whether it is ready: one request, and no model runs
//! for it. A server is asked once however many agents use it, and what it said is kept beside
//! the run directory's sockets for two seconds, so the status line and a `tx tune stats` typed
//! at the same moment ask once.
//!
//! The share of prompt tokens that came from the server's prefix cache is not something the
//! server reports usably (its own rate reads 100% for a model cached by checkpoints), so it is
//! taken from two counters it does keep, between one sample and the next.
//!
//! Three places show it: `tx tune stats` as text or JSON, tmux's status line (`--status`), which
//! only a home view draws, and the status line of an agent's own engine (`--line <agent>`),
//! which is in the agent's pane whatever shows the pane.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tx_client::theme::{Role, Theme, active};
use tx_core::{CoreError, ListFilter, Tmux, TxCore, VerbError, VerbIo, events};

use crate::diagnose::server;
use crate::output::{self, duration, thousands};

const USAGE: &str = "usage: tx tune stats [--json | --status | --line <agent>]\n";
/// How long a sample stands in for a new one.
const FRESH_SECONDS: f64 = 2.0;
/// The model's name in the status line is cut to this many characters.
const NAME_WIDTH: usize = 24;

/// Whether the server can answer an agent.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    /// It does not answer.
    Down,
    /// It holds no text model, and loads none.
    NoModel,
    /// Its last load of a model failed.
    LoadFailed,
    Loading,
    Ready,
}

/// The two counters the cache share is taken from, as they were when it was last taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Counters {
    /// Every prompt token of every completed request.
    prompt_tokens: u64,
    /// The prompt tokens the prefix cache had.
    matched_tokens: u64,
}

/// What a server said of itself, once.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub sampled_at: f64,
    pub health: Health,
    /// The text model it holds, or is loading.
    pub model: Option<String>,
    /// How far a load is, in percent.
    pub load_percent: Option<f64>,
    /// The last completed request of the model it holds: its speeds, its prompt, the memory it
    /// peaked at, and when it ended.
    pub decode_tok_s: Option<f64>,
    pub prefill_tok_s: Option<f64>,
    pub last_prompt_tokens: Option<u64>,
    pub peak_memory_gb: Option<f64>,
    pub last_request_at: Option<f64>,
    pub context_limit: Option<u64>,
    pub in_flight: Option<u64>,
    /// The share of prompt tokens that came from the prefix cache, `0.0` to `1.0`, in the
    /// requests completed between the two samples that last had any between them.
    pub cache_share: Option<f64>,
    counters: Option<Counters>,
}

/// An agent whose model is not the one its server holds: every turn of it makes the server
/// load another model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OtherModel {
    pub agent: String,
    pub model: String,
}

/// One model server, and the running agents on it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ServerStats {
    pub base_url: String,
    pub agents: Vec<String>,
    pub other_model: Vec<OtherModel>,
    #[serde(flatten)]
    pub sample: Sample,
}

impl Sample {
    fn down(now: f64) -> Self {
        Self {
            sampled_at: now,
            health: Health::Down,
            model: None,
            load_percent: None,
            decode_tok_s: None,
            prefill_tok_s: None,
            last_prompt_tokens: None,
            peak_memory_gb: None,
            last_request_at: None,
            context_limit: None,
            in_flight: None,
            cache_share: None,
            counters: None,
        }
    }
}

/// The sample `metrics`, the answer to `GET /metrics`, makes at `now`, after `previous`.
fn read(metrics: &Value, previous: Option<&Sample>, now: f64) -> Sample {
    let (latest, summary, held) = (&metrics["latest"], &metrics["summary"], &metrics["server"]);
    let progress = &held["model_load_progress"];
    let stage = progress["stage"].as_str();
    let loading = held["preload_in_progress"] == true
        || stage.is_some_and(|stage| !["ready", "failed", "cancelled"].contains(&stage));
    let loaded = held["loaded_model"].as_str();
    let health = if loading {
        Health::Loading
    } else if loaded.is_some() && held["model_ready"] != false {
        Health::Ready
    } else if stage == Some("failed") {
        Health::LoadFailed
    } else {
        Health::NoModel
    };
    let model = match health {
        Health::Loading | Health::LoadFailed => progress["model"].as_str().or(loaded),
        _ => loaded,
    };
    // The last request may be one of a model the server has since put away.
    let latest = (health == Health::Ready && latest["model"].as_str() == loaded).then_some(latest);
    let figure = |key: &str| latest.and_then(|latest| latest[key].as_f64());

    let counters = summary["prompt_tokens_total"]
        .as_u64()
        .zip(held["apc"]["matched_tokens"].as_u64())
        .map(|(prompt_tokens, matched_tokens)| Counters {
            prompt_tokens,
            matched_tokens,
        });
    let before = previous.and_then(|previous| previous.counters);
    let idle = summary["in_flight"].as_u64() == Some(0);
    let (cache_share, counters) = match (before, counters) {
        // A counter that went back: the server restarted, or loaded another model.
        (Some(before), Some(after))
            if after.prompt_tokens < before.prompt_tokens
                || after.matched_tokens < before.matched_tokens =>
        {
            (None, Some(after))
        }
        // A request in flight is in one counter and not yet in the other.
        (Some(before), Some(after)) if idle && after.prompt_tokens > before.prompt_tokens => {
            let matched = (after.matched_tokens - before.matched_tokens) as f64;
            let prompt = (after.prompt_tokens - before.prompt_tokens) as f64;
            (Some((matched / prompt).min(1.0)), Some(after))
        }
        (Some(before), Some(_)) => (
            previous.and_then(|previous| previous.cache_share),
            Some(before),
        ),
        (None, after) => (None, after),
        (Some(_), None) => (None, None),
    };

    Sample {
        sampled_at: now,
        health,
        model: model.map(str::to_owned),
        load_percent: progress["stage_percent"]
            .as_f64()
            .filter(|_| health == Health::Loading),
        decode_tok_s: figure("decode_tok_s"),
        prefill_tok_s: figure("prefill_tok_s"),
        last_prompt_tokens: latest.and_then(|latest| latest["prompt_tokens"].as_u64()),
        peak_memory_gb: figure("peak_memory_gb"),
        last_request_at: figure("timestamp_unix"),
        context_limit: held["effective_context_limit"].as_u64(),
        in_flight: summary["in_flight"].as_u64(),
        cache_share,
        counters,
    }
}

/// `<run>/tune-stats-<the address, its punctuation as dashes>.json`.
fn sample_file(run: &Path, base_url: &str) -> PathBuf {
    let name: String = base_url
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect();
    run.join(format!("tune-stats-{name}.json"))
}

/// The sample of the server at `base_url`: the one kept, while it is fresh, else a new one,
/// which is kept in its place.
fn sample(run: &Path, base_url: &str, now: f64) -> std::io::Result<Sample> {
    let file = sample_file(run, base_url);
    let previous: Option<Sample> = std::fs::read(&file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    if let Some(previous) = &previous
        && now - previous.sampled_at < FRESH_SECONDS
    {
        return Ok(previous.clone());
    }
    let sample = match server::get(base_url, "/metrics") {
        Some(metrics) => read(&metrics, previous.as_ref(), now),
        None => Sample::down(now),
    };
    // Written whole and moved into place: another reader never sees half of it.
    std::fs::create_dir_all(run)?;
    let draft = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&draft, serde_json::to_vec(&sample).unwrap())?;
    std::fs::rename(&draft, &file)?;
    Ok(sample)
}

/// The tmux option that says a running agent is on a model server. The status line asks for
/// the segment only while it is set (`plugins/ui/conf/tmux.conf`), so that an IDE with no
/// local model runs nothing for it.
pub const IN_USE_OPTION: &str = "@tx-model-servers";

/// Sets [`IN_USE_OPTION`] on the IDE's tmux server, or unsets it.
fn mark(core: &TxCore, in_use: bool) {
    let tmux = Tmux::new("tmux", core.socket_path(), core.config().tmux_conf_path());
    let arguments = match in_use {
        true => vec!["set-option", "-g", IN_USE_OPTION, "1"],
        false => vec!["set-option", "-gu", IN_USE_OPTION],
    };
    let arguments: Vec<OsString> = arguments.into_iter().map(Into::into).collect();
    // No server, no status line to tell.
    let _ = Command::new(tmux.binary())
        .args(tmux.argv(&arguments))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// The model servers the running agents are on, by address, each sampled once.
pub fn collect(core: &TxCore) -> Result<Vec<ServerStats>, VerbError> {
    let mut servers: BTreeMap<String, Vec<(String, Option<String>)>> = BTreeMap::new();
    for agent in core.list_agents_full(&ListFilter::new().running())? {
        let Some(data) = agent.ext.get(agent.engine.as_str()) else {
            continue;
        };
        let Some(base_url) = data["base_url"].as_str() else {
            continue;
        };
        servers
            .entry(base_url.trim_end_matches('/').to_owned())
            .or_default()
            .push((agent.name, data["model"].as_str().map(str::to_owned)));
    }
    let (run, now) = (&core.config().directories.run, events::now());
    servers
        .into_iter()
        .map(|(base_url, agents)| {
            let sample = sample(run, &base_url, now)
                .map_err(|error| VerbError::Failed(format!("tune stats: {error}")))?;
            let other_model = agents
                .iter()
                .filter(|_| sample.health == Health::Ready)
                .filter_map(|(agent, model)| {
                    let model = model
                        .as_ref()
                        .filter(|model| sample.model.as_ref() != Some(*model))?;
                    Some(OtherModel {
                        agent: agent.clone(),
                        model: model.clone(),
                    })
                })
                .collect();
            Ok(ServerStats {
                base_url,
                agents: agents.into_iter().map(|(agent, _)| agent).collect(),
                other_model,
                sample,
            })
        })
        .collect()
}

/// A model's name without its publisher, cut to [`NAME_WIDTH`].
fn short(model: &str) -> String {
    let name = model.rsplit('/').next().unwrap_or(model);
    if name.chars().count() <= NAME_WIDTH {
        return name.to_owned();
    }
    let cut: String = name.chars().take(NAME_WIDTH - 1).collect();
    format!("{cut}…")
}

fn whole_percent(share: f64) -> String {
    format!("{:.0}%", share * 100.0)
}

/// A sample in words: what is wrong with the server, else its model and the figures there are.
fn words(sample: &Sample) -> Vec<String> {
    let name = sample.model.as_deref().map(short);
    let named = |what: &str| match &name {
        Some(name) => format!("{what} {name}"),
        None => what.to_owned(),
    };
    match sample.health {
        Health::Down => vec!["model server down".to_owned()],
        Health::NoModel => vec!["no model loaded".to_owned()],
        Health::LoadFailed => vec![named("load failed")],
        Health::Loading => vec![match sample.load_percent {
            Some(percent) => format!("{} {percent:.0}%", named("loading")),
            None => named("loading"),
        }],
        Health::Ready => [
            name,
            sample.decode_tok_s.map(|speed| format!("{speed:.0} tok/s")),
            sample
                .cache_share
                .map(|share| format!("cache {}", whole_percent(share))),
            sample
                .peak_memory_gb
                .map(|memory| format!("{memory:.0} GB")),
        ]
        .into_iter()
        .flatten()
        .collect(),
    }
}

/// The servers as one segment of tmux's status line, with the space that parts it from what
/// follows; nothing when there is no server. A server that is ready is its model and figures,
/// muted; anything else, and an agent on another model, is in the signal colour.
pub fn segment(servers: &[ServerStats], theme: &Theme) -> String {
    let (muted, signal) = (
        theme.tmux_fg_style(Role::Muted),
        theme.tmux_fg_style(Role::Signal),
    );
    let mut text = String::new();
    for server in servers {
        let style = match server.sample.health {
            Health::Ready => &muted,
            _ => &signal,
        };
        let parts = words(&server.sample);
        let _ = write!(text, "#[{style}]{}#[default]", parts.join(" · "));
        if let Some(first) = server.other_model.first() {
            let more = match server.other_model.len() - 1 {
                0 => String::new(),
                more => format!(" +{more}"),
            };
            let _ = write!(
                text,
                " #[{signal}]{} wants {}{more}#[default]",
                first.agent,
                short(&first.model)
            );
        }
        text.push_str("  ");
    }
    text
}

/// One agent's server as a line of plain text, for the status line an engine's own program
/// draws: the engine's kind, then the server in the words of the segment. `wanted` is the
/// agent's model; a ready server that holds another says so in place of that one's figures.
pub fn line(engine: &str, wanted: Option<&str>, sample: &Sample) -> String {
    let mut parts = vec![engine.to_owned()];
    match wanted
        .filter(|wanted| sample.health == Health::Ready && sample.model.as_deref() != Some(*wanted))
    {
        Some(wanted) => {
            parts.push(format!("{} is not loaded", short(wanted)));
            parts.extend(
                sample
                    .model
                    .as_deref()
                    .map(|held| format!("the server holds {}", short(held))),
            );
        }
        None => parts.extend(words(sample)),
    }
    parts.join(" · ")
}

/// The servers as text, a block each.
pub fn render(servers: &[ServerStats], now: f64) -> String {
    if servers.is_empty() {
        return "no running agent is on a model server\n".to_owned();
    }
    let mut text = String::new();
    for (index, server) in servers.iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        let sample = &server.sample;
        let state = match sample.health {
            Health::Down => "down".to_owned(),
            Health::NoModel => "no model loaded".to_owned(),
            Health::LoadFailed => "load failed".to_owned(),
            Health::Loading => match sample.load_percent {
                Some(percent) => format!("loading {percent:.0}%"),
                None => "loading".to_owned(),
            },
            Health::Ready => "ready".to_owned(),
        };
        let _ = writeln!(
            text,
            "{}  {state}{}",
            server.base_url,
            sample
                .model
                .as_ref()
                .map(|model| format!("  {model}"))
                .unwrap_or_default()
        );
        let mut line = |label: &str, value: Option<String>| {
            if let Some(value) = value {
                let _ = writeln!(text, "{label:<13} {value}");
            }
        };
        line("agents", Some(server.agents.join(", ")));
        line(
            "decode",
            sample.decode_tok_s.map(|speed| format!("{speed:.0} tok/s")),
        );
        line(
            "prefill",
            sample
                .prefill_tok_s
                .map(|speed| format!("{} tok/s", thousands(speed.round() as u64))),
        );
        line(
            "cache",
            sample.cache_share.map(|share| {
                format!(
                    "{} of prompt tokens, in the last requests",
                    whole_percent(share)
                )
            }),
        );
        line(
            "memory",
            sample
                .peak_memory_gb
                .map(|memory| format!("{memory:.1} GB at the last request's peak")),
        );
        line(
            "last request",
            sample.last_request_at.map(|at| {
                let ago = duration(((now - at).max(0.0) * 1000.0) as u64);
                match (sample.last_prompt_tokens, sample.context_limit) {
                    (Some(prompt), Some(limit)) => format!(
                        "{ago} ago · prompt {} of {} tokens",
                        thousands(prompt),
                        thousands(limit)
                    ),
                    (Some(prompt), None) => {
                        format!("{ago} ago · prompt {} tokens", thousands(prompt))
                    }
                    (None, _) => format!("{ago} ago"),
                }
            }),
        );
        line(
            "in flight",
            sample
                .in_flight
                .filter(|requests| *requests > 0)
                .map(|requests| requests.to_string()),
        );
        for other in &server.other_model {
            line(
                "other model",
                Some(format!(
                    "{} wants {}: each of its turns makes the server load it",
                    other.agent, other.model
                )),
            );
        }
    }
    text
}

/// `tx tune stats --line <agent>`: nothing for an agent that is on no model server.
fn run_line(core: &TxCore, io: &mut VerbIo<'_>, target: &str) -> Result<i32, VerbError> {
    let agent_id = match core.resolve(target) {
        Ok(id) => id,
        Err(CoreError::NotFound(_)) => {
            let _ = writeln!(io.stderr, "tune stats: agent '{target}' not found");
            return Ok(1);
        }
        Err(error) => return Err(error.into()),
    };
    let agent = core.get_agent(&agent_id)?;
    let data = agent.ext.get(agent.engine.as_str());
    let Some(base_url) = data.and_then(|data| data["base_url"].as_str()) else {
        return Ok(0);
    };
    let sample = sample(
        &core.config().directories.run,
        base_url.trim_end_matches('/'),
        events::now(),
    )
    .map_err(|error| VerbError::Failed(format!("tune stats: {error}")))?;
    // An agent's own status line is what wakes the one of the home view.
    mark(core, true);
    let wanted = data.and_then(|data| data["model"].as_str());
    output::text(io, &line(agent.engine.as_str(), wanted, &sample))?;
    Ok(0)
}

/// `tx tune stats [--json | --status | --line <agent>]`.
pub fn run(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let form = match argv {
        [] => "",
        [flag, agent] if flag == "--line" => return run_line(core, io, agent),
        [flag] if ["--json", "--status"].contains(&flag.as_str()) => flag.as_str(),
        _ => {
            let _ = io.stderr.write_all(USAGE.as_bytes());
            return Ok(2);
        }
    };
    let servers = collect(core)?;
    // The status line's own asking keeps the mark as it is while there are servers, and
    // takes it away with the last of them; asking by hand sets it.
    match (servers.is_empty(), form) {
        (true, _) => mark(core, false),
        (false, "--status") => {}
        (false, _) => mark(core, true),
    }
    match form {
        "--json" => output::json(io, &servers)?,
        "--status" => output::text(io, &segment(&servers, active()))?,
        _ => output::text(io, &render(&servers, events::now()))?,
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// `/metrics` of a server that holds `qwen4` and is idle, with these counters.
    fn metrics(prompt_tokens: u64, matched_tokens: u64) -> Value {
        json!({
            "latest": {
                "timestamp_unix": 100.0, "endpoint": "/v1/messages", "model": "org/qwen4",
                "prompt_tokens": 5060, "prefill_tok_s": 1067.4, "decode_tok_s": 48.7,
                "peak_memory_gb": 52.13,
            },
            "summary": { "in_flight": 0, "prompt_tokens_total": prompt_tokens },
            "server": {
                "loaded_model": "org/qwen4", "model_ready": true, "preload_in_progress": false,
                "model_load_progress": { "stage": "ready", "stage_percent": null, "model": "org/qwen4" },
                "effective_context_limit": 1_048_576,
                "apc": { "matched_tokens": matched_tokens, "token_hit_rate": 1.0 },
            },
        })
    }

    fn stats(sample: Sample) -> ServerStats {
        ServerStats {
            base_url: "http://127.0.0.1:8095".to_owned(),
            agents: vec!["a".to_owned(), "b".to_owned()],
            other_model: Vec::new(),
            sample,
        }
    }

    #[test]
    fn a_ready_server_is_its_last_request_and_what_it_holds() {
        let sample = read(&metrics(1000, 0), None, 200.0);
        assert_eq!(sample.health, Health::Ready);
        assert_eq!(sample.model.as_deref(), Some("org/qwen4"));
        assert_eq!(sample.decode_tok_s, Some(48.7));
        assert_eq!(sample.prefill_tok_s, Some(1067.4));
        assert_eq!(sample.peak_memory_gb, Some(52.13));
        assert_eq!(sample.last_prompt_tokens, Some(5060));
        assert_eq!(sample.context_limit, Some(1_048_576));
        assert_eq!(
            sample.cache_share, None,
            "nothing to take a share between yet"
        );
    }

    #[test]
    fn the_cache_share_is_what_the_counters_gained_between_two_idle_samples() {
        let first = read(&metrics(1000, 0), None, 1.0);
        // 4,000 prompt tokens since, 3,000 of them from cache; the server's own rate says 100%.
        let second = read(&metrics(5000, 3000), Some(&first), 4.0);
        assert_eq!(second.cache_share, Some(0.75));
        // Nothing completed since: the share stands.
        let third = read(&metrics(5000, 3000), Some(&second), 7.0);
        assert_eq!(third.cache_share, Some(0.75));
        // A request in flight has matched and not yet completed: the share waits for it.
        let mut busy = metrics(5000, 3900);
        busy["summary"]["in_flight"] = json!(1);
        let fourth = read(&busy, Some(&third), 10.0);
        assert_eq!(fourth.cache_share, Some(0.75));
        let fifth = read(&metrics(6000, 3900), Some(&fourth), 13.0);
        assert_eq!(fifth.cache_share, Some(0.9));
        // The cache stopped hitting.
        let sixth = read(&metrics(16_000, 3900), Some(&fifth), 16.0);
        assert_eq!(sixth.cache_share, Some(0.0));
        // Another model was loaded: its counters start again, and there is no share yet.
        let seventh = read(&metrics(16_500, 0), Some(&sixth), 19.0);
        assert_eq!(seventh.cache_share, None);
        let eighth = read(&metrics(17_500, 500), Some(&seventh), 22.0);
        assert_eq!(eighth.cache_share, Some(0.5));
    }

    #[test]
    fn a_server_that_is_not_ready_says_why_and_shows_no_request_of_another_model() {
        let mut loading = metrics(1000, 0);
        loading["server"]["preload_in_progress"] = json!(true);
        loading["server"]["model_load_progress"] =
            json!({ "stage": "loading", "stage_percent": 42.0, "model": "org/qwen3" });
        let sample = read(&loading, None, 1.0);
        assert_eq!(sample.health, Health::Loading);
        assert_eq!(sample.model.as_deref(), Some("org/qwen3"));
        assert_eq!(
            (sample.load_percent, sample.decode_tok_s),
            (Some(42.0), None)
        );

        let mut failed = metrics(1000, 0);
        failed["server"]["loaded_model"] = Value::Null;
        failed["server"]["model_load_progress"] =
            json!({ "stage": "failed", "model": "org/qwen3" });
        assert_eq!(read(&failed, None, 1.0).health, Health::LoadFailed);

        let mut empty = metrics(1000, 0);
        empty["server"]["loaded_model"] = Value::Null;
        empty["server"]["model_load_progress"] = Value::Null;
        assert_eq!(read(&empty, None, 1.0).health, Health::NoModel);

        // Ready, and the last request was another model's.
        let mut swapped = metrics(1000, 0);
        swapped["latest"]["model"] = json!("org/qwen3");
        let sample = read(&swapped, None, 1.0);
        assert_eq!((sample.health, sample.decode_tok_s), (Health::Ready, None));
    }

    #[test]
    fn the_segment_is_the_model_and_its_figures_or_what_is_wrong() {
        let theme = active();
        let (muted, signal) = (
            theme.tmux_fg_style(Role::Muted),
            theme.tmux_fg_style(Role::Signal),
        );
        assert_eq!(segment(&[], theme), "");

        let first = read(&metrics(1000, 0), None, 1.0);
        let ready = read(&metrics(2000, 990), Some(&first), 4.0);
        assert_eq!(
            segment(&[stats(ready.clone())], theme),
            format!("#[{muted}]qwen4 · 49 tok/s · cache 99% · 52 GB#[default]  ")
        );
        let mut others = stats(ready);
        others.other_model = vec![
            OtherModel {
                agent: "old".to_owned(),
                model: "org/Qwen3.6-27B-8bit-with-a-very-long-name".to_owned(),
            },
            OtherModel {
                agent: "older".to_owned(),
                model: "org/qwen3".to_owned(),
            },
        ];
        assert_eq!(
            segment(&[others], theme),
            format!(
                "#[{muted}]qwen4 · 49 tok/s · cache 99% · 52 GB#[default] \
                 #[{signal}]old wants Qwen3.6-27B-8bit-with-a… +1#[default]  "
            )
        );
        assert_eq!(
            segment(&[stats(Sample::down(1.0))], theme),
            format!("#[{signal}]model server down#[default]  ")
        );
    }

    #[test]
    fn the_line_of_an_agent_is_its_engine_then_its_server_in_plain_text() {
        let first = read(&metrics(1000, 0), None, 1.0);
        let ready = read(&metrics(2000, 990), Some(&first), 4.0);
        assert_eq!(
            line("neywa", Some("org/qwen4"), &ready),
            "neywa · qwen4 · 49 tok/s · cache 99% · 52 GB"
        );
        assert_eq!(
            line("neywa", Some("org/qwen3"), &ready),
            "neywa · qwen3 is not loaded · the server holds qwen4"
        );
        assert_eq!(
            line("neywa", Some("org/qwen4"), &Sample::down(1.0)),
            "neywa · model server down"
        );
        // While another model loads, that is what is said, not that the agent's is missing.
        let mut loading = metrics(1000, 0);
        loading["server"]["preload_in_progress"] = json!(true);
        loading["server"]["model_load_progress"] =
            json!({ "stage": "loading", "stage_percent": 42.0, "model": "org/qwen3" });
        assert_eq!(
            line("neywa", Some("org/qwen4"), &read(&loading, None, 1.0)),
            "neywa · loading qwen3 42%"
        );
    }

    #[test]
    fn a_fresh_sample_is_kept_and_an_unreachable_server_is_down() {
        let run = tempfile::tempdir().unwrap();
        // Nothing listens on port 1.
        let base_url = "http://127.0.0.1:1";
        let first = sample(run.path(), base_url, 10.0).unwrap();
        assert_eq!(first.health, Health::Down);
        assert_eq!(
            sample_file(run.path(), base_url).file_name().unwrap(),
            "tune-stats-http---127-0-0-1-1.json"
        );
        // Within two seconds the kept one is what is said.
        assert_eq!(sample(run.path(), base_url, 11.5).unwrap().sampled_at, 10.0);
        assert_eq!(sample(run.path(), base_url, 12.5).unwrap().sampled_at, 12.5);
    }

    #[test]
    fn the_text_is_a_block_per_server() {
        assert_eq!(render(&[], 0.0), "no running agent is on a model server\n");
        let first = read(&metrics(1000, 0), None, 1.0);
        let mut server = stats(read(&metrics(2000, 990), Some(&first), 4.0));
        server.other_model = vec![OtherModel {
            agent: "b".to_owned(),
            model: "org/qwen3".to_owned(),
        }];
        assert_eq!(
            render(&[server], 280.0),
            "http://127.0.0.1:8095  ready  org/qwen4\n\
             agents        a, b\n\
             decode        49 tok/s\n\
             prefill       1,067 tok/s\n\
             cache         99% of prompt tokens, in the last requests\n\
             memory        52.1 GB at the last request's peak\n\
             last request  3m 00s ago · prompt 5,060 of 1,048,576 tokens\n\
             other model   b wants org/qwen3: each of its turns makes the server load it\n"
        );
    }
}
