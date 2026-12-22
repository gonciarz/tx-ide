//! `tx tune diagnose <agent>`: how a real agent's session went, read from its transcript.

mod claude;
pub(crate) mod server;

use std::fmt::Write as _;
use std::path::PathBuf;

use serde::Serialize;
use tx_core::{Agent, CoreError, TxCore, VerbError, VerbIo};

use crate::output::{self, Align, Table, duration, percent, thousands};
use server::ServerHealth;

const USAGE: &str = "usage: tx tune diagnose <agent> [--json]\n";

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DiagnoseReport {
    pub agent: String,
    pub id: String,
    pub engine: String,
    pub state: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub transcript_path: Option<String>,
    pub transcript_source: &'static str,
    pub skipped_lines: u64,
    pub summary: Option<Summary>,
    pub server: Option<ServerHealth>,
    pub signals: Vec<Signal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LongestStep {
    pub step: u64,
    pub duration_ms: u64,
    pub output_tokens: u64,
    pub thinking_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Summary {
    pub steps: u64,
    pub turns: u64,
    pub first_prompt_tokens: Option<u64>,
    pub largest_prompt_tokens: Option<u64>,
    pub last_prompt_tokens: Option<u64>,
    pub total_prompt_tokens: u64,
    pub context_window: Option<u64>,
    pub peak_context_pct: Option<f64>,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub uncached_input_tokens: u64,
    pub cache_read_pct: Option<f64>,
    pub full_cache_misses: u64,
    pub total_step_ms: Option<u64>,
    pub median_step_ms: Option<u64>,
    pub longest_step: Option<LongestStep>,
    pub output_tokens: u64,
    pub thinking_tokens: Option<u64>,
    pub thinking_ms: Option<u64>,
    pub thinking_characters: Option<u64>,
    pub thinking_only_end_steps: u64,
    pub compactions: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Signal {
    FullCacheMiss {
        step: u64,
        prompt_tokens: u64,
    },
    ThinkingOnlyEnd {
        step: u64,
        output_tokens: u64,
        thinking_ms: Option<u64>,
        thinking_characters: Option<u64>,
        stop_reason: Option<String>,
        tool_call_in_thinking: bool,
    },
    Compaction {
        after_step: u64,
        trigger: Option<String>,
        pre_tokens: Option<u64>,
        post_tokens: Option<u64>,
        duration_ms: Option<u64>,
    },
}

pub(crate) struct Step {
    pub step: u64,
    pub prompt_tokens: u64,
    pub uncached_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub duration_ms: Option<u64>,
    pub thinking_tokens: Option<u64>,
    pub thinking_duration_ms: Option<u64>,
    pub thinking_characters: Option<u64>,
    pub stop_reason: Option<String>,
    pub thinking_only_end: bool,
    pub tool_call_in_thinking: bool,
}

pub(crate) struct Compaction {
    pub after_step: u64,
    pub trigger: Option<String>,
    pub pre_tokens: Option<u64>,
    pub post_tokens: Option<u64>,
    pub duration_ms: Option<u64>,
}

pub(crate) struct ParsedTranscript {
    pub steps: Vec<Step>,
    pub turns: u64,
    pub compactions: Vec<Compaction>,
    pub latest_model: Option<String>,
    pub skipped_lines: u64,
}

pub fn run(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let (target, json) = match parse_arguments(argv) {
        Ok(parsed) => parsed,
        Err(message) => {
            let _ = writeln!(io.stderr, "{message}\n{USAGE}");
            return Ok(2);
        }
    };
    let agent_id = match core.resolve(&target) {
        Ok(id) => id,
        Err(CoreError::NotFound(_)) => {
            let _ = writeln!(io.stderr, "tune diagnose: agent '{target}' not found");
            return Ok(1);
        }
        Err(error) => return Err(error.into()),
    };

    let agent = core.get_agent(&agent_id)?;
    let report = diagnose_agent(core, &agent)?;
    if json {
        output::json(io, &report)?;
    } else {
        output::text(io, &render_text(&report))?;
    }
    Ok(0)
}

fn parse_arguments(argv: &[String]) -> Result<(String, bool), String> {
    let mut agent = None;
    let mut json = false;
    for argument in argv {
        match argument.as_str() {
            "--json" => json = true,
            flag if flag.starts_with('-') => {
                return Err(format!("tune diagnose: unknown flag {flag:?}"));
            }
            _ if agent.is_some() => {
                return Err(format!("tune diagnose: unexpected argument {argument:?}"));
            }
            _ => agent = Some(argument.clone()),
        }
    }
    Ok((
        agent.ok_or_else(|| "tune diagnose: missing <agent>".to_owned())?,
        json,
    ))
}

pub fn diagnose_agent(core: &TxCore, agent: &Agent) -> Result<DiagnoseReport, VerbError> {
    let engine = agent.engine.as_str();
    let extension = agent.ext.get(engine);
    let mut model = extension
        .and_then(|data| data["model"].as_str())
        .map(str::to_owned);
    let effort = extension
        .and_then(|data| data["effort"].as_str())
        .map(str::to_owned);
    let server = extension
        .and_then(|data| data["base_url"].as_str())
        .and_then(server::fetch_health);
    let (transcript_source, transcript_path) = locate_transcript(core, agent)?;

    let mut skipped_lines = 0;
    let mut summary = None;
    let mut signals = Vec::new();
    let mut note = None;

    match (engine, transcript_source, transcript_path.as_deref()) {
        ("claude" | "neywa", "live" | "archive", Some(path)) => {
            let parsed = claude::parse_file(path)
                .map_err(|error| VerbError::Failed(format!("{}: {error}", path.display())))?;
            skipped_lines = parsed.skipped_lines;
            if let Some(transcript_model) = parsed.latest_model.clone() {
                model = Some(transcript_model);
            }
            if parsed.steps.is_empty() {
                note = Some("transcript contains no recorded model steps yet".to_owned());
            }
            // Only attribute the server's context limit when it holds this session's model.
            let context_window = server
                .as_ref()
                .filter(|health| health.loaded_model.is_some() && health.loaded_model == model)
                .and_then(|health| health.effective_context_limit);
            let (built_summary, built_signals) = summarize(&parsed, context_window);
            summary = Some(built_summary);
            signals = built_signals;
        }
        ("claude" | "neywa", _, _) => {
            note = Some("no live or archived transcript found for this agent".to_owned());
        }
        _ => {
            note = Some(format!("no transcript reader for engine \"{engine}\" yet"));
        }
    }

    Ok(DiagnoseReport {
        agent: agent.name.clone(),
        id: agent.id.to_string(),
        engine: engine.to_owned(),
        state: agent.state.as_str().to_owned(),
        model,
        effort,
        transcript_path: transcript_path.map(|path| path.to_string_lossy().into_owned()),
        transcript_source,
        skipped_lines,
        summary,
        server,
        signals,
        note,
    })
}

fn locate_transcript(
    core: &TxCore,
    agent: &Agent,
) -> Result<(&'static str, Option<PathBuf>), VerbError> {
    let (mut conversation_id, mut live_path) = match core.conversation(&agent.id) {
        Ok(Some(conversation)) => (Some(conversation.id), Some(conversation.transcript_path)),
        // Fall back to stored ext + archive when the engine plugin is disabled (e.g. neywa).
        Ok(None) | Err(CoreError::EngineDisabled(_)) => (None, None),
        Err(error) => return Err(error.into()),
    };

    let extension = agent.ext.get(agent.engine.as_str());
    conversation_id = conversation_id
        .or_else(|| {
            extension
                .and_then(|data| data["conversation_id"].as_str())
                .map(str::to_owned)
        })
        .or_else(|| Some(agent.id.to_string()));
    live_path = live_path.or_else(|| {
        extension
            .and_then(|data| data["transcript_path"].as_str())
            .map(PathBuf::from)
    });

    if let Some(path) = live_path.as_ref().filter(|path| path.is_file()) {
        return Ok(("live", Some(path.clone())));
    }
    if let Some(id) = conversation_id.as_deref() {
        let archived = core
            .config()
            .archive_directory(&agent.id)
            .join(format!("{id}.jsonl"));
        if archived.is_file() {
            return Ok(("archive", Some(archived)));
        }
    }
    Ok(("missing", live_path))
}

fn summarize(parsed: &ParsedTranscript, context_window: Option<u64>) -> (Summary, Vec<Signal>) {
    let steps = &parsed.steps;
    let total_prompt_tokens: u64 = steps.iter().map(|step| step.prompt_tokens).sum();
    let largest_prompt_tokens = steps.iter().map(|step| step.prompt_tokens).max();
    let cache_read_tokens: u64 = steps.iter().map(|step| step.cache_read_tokens).sum();
    let cache_creation_tokens: u64 = steps.iter().map(|step| step.cache_creation_tokens).sum();
    let uncached_input_tokens: u64 = steps.iter().map(|step| step.uncached_tokens).sum();
    let output_tokens: u64 = steps.iter().map(|step| step.output_tokens).sum();

    let mut durations: Vec<u64> = steps.iter().filter_map(|step| step.duration_ms).collect();
    let total_step_ms = (!durations.is_empty()).then(|| durations.iter().copied().sum());
    let median_step_ms = median(&mut durations);
    let longest_step = steps
        .iter()
        .filter_map(|step| {
            step.duration_ms.map(|duration_ms| LongestStep {
                step: step.step,
                duration_ms,
                output_tokens: step.output_tokens,
                thinking_ms: step.thinking_duration_ms,
            })
        })
        .max_by_key(|longest| longest.duration_ms);

    let mut full_cache_misses = 0u64;
    let mut thinking_only_end_steps = 0u64;
    let mut signals = Vec::new();
    for step in steps {
        if step.step > 1 && step.cache_read_tokens == 0 && step.prompt_tokens > 0 {
            full_cache_misses += 1;
            signals.push(Signal::FullCacheMiss {
                step: step.step,
                prompt_tokens: step.prompt_tokens,
            });
        }
        if step.thinking_only_end {
            thinking_only_end_steps += 1;
            signals.push(Signal::ThinkingOnlyEnd {
                step: step.step,
                output_tokens: step.output_tokens,
                thinking_ms: step.thinking_duration_ms,
                thinking_characters: step.thinking_characters,
                stop_reason: step.stop_reason.clone(),
                tool_call_in_thinking: step.tool_call_in_thinking,
            });
        }
    }
    for compaction in &parsed.compactions {
        signals.push(Signal::Compaction {
            after_step: compaction.after_step,
            trigger: compaction.trigger.clone(),
            pre_tokens: compaction.pre_tokens,
            post_tokens: compaction.post_tokens,
            duration_ms: compaction.duration_ms,
        });
    }

    let summary = Summary {
        steps: steps.len() as u64,
        turns: parsed.turns,
        first_prompt_tokens: steps.first().map(|step| step.prompt_tokens),
        largest_prompt_tokens,
        last_prompt_tokens: steps.last().map(|step| step.prompt_tokens),
        total_prompt_tokens,
        context_window,
        peak_context_pct: match (largest_prompt_tokens, context_window) {
            (Some(largest), Some(window)) if window > 0 => Some(round_tenths(largest, window)),
            _ => None,
        },
        cache_read_tokens,
        cache_creation_tokens,
        uncached_input_tokens,
        cache_read_pct: (total_prompt_tokens > 0)
            .then(|| round_tenths(cache_read_tokens, total_prompt_tokens)),
        full_cache_misses,
        total_step_ms,
        median_step_ms,
        longest_step,
        output_tokens,
        thinking_tokens: sum_optional(steps.iter().map(|step| step.thinking_tokens)),
        thinking_ms: sum_optional(steps.iter().map(|step| step.thinking_duration_ms)),
        thinking_characters: sum_optional(steps.iter().map(|step| step.thinking_characters)),
        thinking_only_end_steps,
        compactions: parsed.compactions.len() as u64,
    };
    (summary, signals)
}

fn sum_optional(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    values
        .flatten()
        .fold(None, |total, value| Some(total.unwrap_or(0) + value))
}

fn median(values: &mut [u64]) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let middle = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[middle])
    } else {
        Some((values[middle - 1] + values[middle]) / 2)
    }
}

fn round_tenths(part: u64, whole: u64) -> f64 {
    ((part as f64 / whole as f64) * 1000.0).round() / 10.0
}

fn join_parts(parts: impl IntoIterator<Item = Option<String>>) -> String {
    parts.into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

fn plural<'a>(count: u64, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

fn render_text(report: &DiagnoseReport) -> String {
    let mut text = String::new();
    let header = join_parts([
        Some(report.agent.clone()),
        Some(report.engine.clone()),
        report.model.clone(),
        report
            .effort
            .as_deref()
            .map(|effort| format!("effort {effort}")),
        Some(report.state.clone()),
    ]);
    let transcript = join_parts([
        Some(report.transcript_source.to_owned()),
        report.summary.as_ref().map(|summary| {
            format!(
                "{} {}",
                thousands(summary.steps),
                plural(summary.steps, "step", "steps")
            )
        }),
        report.summary.as_ref().map(|summary| {
            format!(
                "{} {}",
                thousands(summary.turns),
                plural(summary.turns, "turn", "turns")
            )
        }),
        (report.skipped_lines > 0).then(|| format!("{} skipped", thousands(report.skipped_lines))),
    ]);
    let _ = writeln!(text, "{header}\ntranscript  {transcript}");

    if let Some(summary) = &report.summary {
        let mut table = Table::new([Align::Left, Align::Right, Align::Left]);
        if let Some(first) = summary.first_prompt_tokens {
            table.row(["prompt first", &thousands(first), "tokens"]);
        }
        if let Some(largest) = summary.largest_prompt_tokens {
            let detail = match summary.context_window {
                Some(window) if window > 0 => format!(
                    "tokens ({} of {})",
                    percent(largest, window),
                    thousands(window)
                ),
                _ => "tokens".to_owned(),
            };
            table.row(["prompt largest", &thousands(largest), &detail]);
        }
        if let Some(last) = summary.last_prompt_tokens {
            table.row(["prompt last", &thousands(last), "tokens"]);
        }
        let cache_note = if summary.total_prompt_tokens > 0 {
            format!(
                "tokens ({})",
                percent(summary.cache_read_tokens, summary.total_prompt_tokens)
            )
        } else {
            "tokens".to_owned()
        };
        table.row([
            "from cache",
            &thousands(summary.cache_read_tokens),
            &cache_note,
        ]);
        if summary.cache_creation_tokens > 0 {
            table.row([
                "cache creation",
                &thousands(summary.cache_creation_tokens),
                "tokens",
            ]);
        }
        table.row([
            "uncached",
            &thousands(summary.uncached_input_tokens),
            "tokens",
        ]);
        table.row([
            "full misses",
            &thousands(summary.full_cache_misses),
            "after step 1",
        ]);
        table.row(["output", &thousands(summary.output_tokens), "tokens"]);
        if let Some(total_ms) = summary.total_step_ms {
            let detail = join_parts([
                summary
                    .median_step_ms
                    .map(|milliseconds| format!("median {}", duration(milliseconds))),
                summary.longest_step.as_ref().map(|longest| {
                    let extras = join_parts([
                        Some(format!("step {}", longest.step)),
                        Some(format!("{} output", thousands(longest.output_tokens))),
                        longest
                            .thinking_ms
                            .map(|milliseconds| format!("thinking {}", duration(milliseconds))),
                    ]);
                    format!("longest {} ({extras})", duration(longest.duration_ms))
                }),
            ]);
            table.row(["step time", &duration(total_ms), &detail]);
        }
        if let Some(tokens) = summary.thinking_tokens {
            table.row(["thinking tokens", &thousands(tokens), "tokens"]);
        }
        if let Some(milliseconds) = summary.thinking_ms {
            table.row(["thinking time", &duration(milliseconds), ""]);
        }
        if let Some(characters) = summary.thinking_characters {
            table.row(["thinking text", &thousands(characters), "characters"]);
        }
        table.row([
            "nothing done",
            &thousands(summary.thinking_only_end_steps),
            plural(
                summary.thinking_only_end_steps,
                "thinking-only end step",
                "thinking-only end steps",
            ),
        ]);
        if summary.compactions > 0 {
            table.row(["compactions", &thousands(summary.compactions), ""]);
        }
        text.push('\n');
        text.push_str(&table.render());
    }

    if let Some(server) = &report.server {
        text.push('\n');
        text.push_str(&render_server(server));
    }

    if !report.signals.is_empty() {
        let _ = writeln!(text, "\nsignals ({})", report.signals.len());
        let mut table = Table::new([Align::Left, Align::Left]);
        for signal in &report.signals {
            let (kind, detail) = format_signal(signal);
            table.row([format!("  {kind}"), detail]);
        }
        text.push_str(&table.render());
    }

    if let Some(note) = &report.note {
        let _ = writeln!(text, "\nnote: {note}");
    }
    text
}

/// Bytes as gibibytes, `24.0 GiB`.
fn gibibytes(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// The server's lines: what it holds, then its prefix cache, when it says anything of one.
fn render_server(server: &ServerHealth) -> String {
    let info = join_parts([
        server.loaded_model.clone(),
        server
            .effective_context_limit
            .map(|limit| format!("context {}", thousands(limit))),
        match (&server.loaded_tool_parser, &server.loaded_model) {
            (Some(parser), _) => Some(format!("tool parser {parser}")),
            (None, Some(_)) => Some("no tool parser".to_owned()),
            (None, None) => None,
        },
    ]);
    let mut text = format!("server  {}  {info}\n", server.base_url);
    let cache = &server.apc;
    let figures = join_parts([
        cache
            .enabled
            .map(|enabled| if enabled { "on" } else { "off" }.to_owned()),
        cache
            .token_hit_rate
            .map(|rate| format!("{:.1}% of tokens found, all clients", rate * 100.0)),
        cache
            .checkpoint_entries
            .map(|entries| format!("{entries} {}", plural(entries, "checkpoint", "checkpoints"))),
        match (cache.resident_bytes, cache.memory_max_bytes) {
            (Some(resident), Some(max)) => Some(format!(
                "{} of {} in memory",
                gibibytes(resident),
                gibibytes(max)
            )),
            (None, Some(max)) => Some(format!("up to {} in memory", gibibytes(max))),
            (_, None) => None,
        },
    ]);
    if !figures.is_empty() {
        let _ = writeln!(text, "prefix cache  {figures}");
    }
    text
}

fn format_signal(signal: &Signal) -> (&'static str, String) {
    match signal {
        Signal::FullCacheMiss {
            step,
            prompt_tokens,
        } => (
            "full_cache_miss",
            format!("step {step} · prompt {} tokens", thousands(*prompt_tokens)),
        ),
        Signal::ThinkingOnlyEnd {
            step,
            output_tokens,
            thinking_ms,
            thinking_characters,
            stop_reason,
            tool_call_in_thinking,
        } => (
            "thinking_only_end",
            join_parts([
                Some(format!("step {step}")),
                tool_call_in_thinking.then(|| "<tool_call> in thinking".to_owned()),
                Some(format!("{} output tokens", thousands(*output_tokens))),
                thinking_ms.map(|milliseconds| format!("thinking {}", duration(milliseconds))),
                thinking_characters
                    .map(|characters| format!("{} characters", thousands(characters))),
                stop_reason
                    .as_deref()
                    .map(|reason| format!("stop_reason {reason}")),
            ]),
        ),
        Signal::Compaction {
            after_step,
            trigger,
            pre_tokens,
            post_tokens,
            duration_ms,
        } => (
            "compaction",
            join_parts([
                Some(format!("after step {after_step}")),
                trigger.clone(),
                pre_tokens
                    .zip(*post_tokens)
                    .map(|(pre, post)| format!("{} -> {} tokens", thousands(pre), thousands(post))),
                duration_ms.map(duration),
            ]),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use server::PrefixCache;

    #[test]
    fn the_server_is_what_it_holds_and_its_prefix_cache_when_it_has_one() {
        let mut server = ServerHealth {
            base_url: "http://127.0.0.1:8095".to_owned(),
            loaded_model: Some("qwen4".to_owned()),
            effective_context_limit: Some(1_048_576),
            loaded_tool_parser: Some("qwen3_coder".to_owned()),
            apc: PrefixCache {
                enabled: Some(true),
                token_hit_rate: Some(0.789),
                checkpoint_entries: Some(16),
                memory_max_bytes: Some(24 << 30),
                resident_bytes: Some(3 << 29),
            },
        };
        assert_eq!(
            render_server(&server),
            "server  http://127.0.0.1:8095  qwen4 · context 1,048,576 · tool parser qwen3_coder\n\
             prefix cache  on · 78.9% of tokens found, all clients · 16 checkpoints · \
             1.5 GiB of 24.0 GiB in memory\n"
        );
        server.loaded_tool_parser = None;
        server.apc = PrefixCache::default();
        assert_eq!(
            render_server(&server),
            "server  http://127.0.0.1:8095  qwen4 · context 1,048,576 · no tool parser\n"
        );
    }

    fn step(number: u64, prompt: u64, cache_read: u64, duration_ms: u64) -> Step {
        Step {
            step: number,
            prompt_tokens: prompt,
            uncached_tokens: prompt - cache_read,
            cache_creation_tokens: 0,
            cache_read_tokens: cache_read,
            output_tokens: 100,
            duration_ms: Some(duration_ms),
            thinking_tokens: None,
            thinking_duration_ms: None,
            thinking_characters: None,
            stop_reason: Some("tool_use".to_owned()),
            thinking_only_end: false,
            tool_call_in_thinking: false,
        }
    }

    #[test]
    fn summarize_reports_longest_step_and_combined_thinking_only_signal() {
        let mut slow = step(3, 30_000, 0, 90_000);
        slow.output_tokens = 2_000;
        slow.thinking_duration_ms = Some(80_000);
        slow.thinking_only_end = true;
        slow.tool_call_in_thinking = true;
        slow.thinking_characters = Some(420);
        let parsed = ParsedTranscript {
            steps: vec![
                step(1, 10_000, 0, 10_000),
                step(2, 20_000, 15_000, 10_000),
                slow,
            ],
            turns: 1,
            compactions: Vec::new(),
            latest_model: None,
            skipped_lines: 0,
        };
        let (summary, signals) = summarize(&parsed, Some(100_000));
        assert_eq!(summary.peak_context_pct, Some(30.0));
        assert_eq!(summary.full_cache_misses, 1);
        assert_eq!(
            summary.longest_step,
            Some(LongestStep {
                step: 3,
                duration_ms: 90_000,
                output_tokens: 2_000,
                thinking_ms: Some(80_000),
            })
        );
        assert_eq!(summary.thinking_tokens, None);
        assert_eq!(signals.len(), 2);
        assert!(matches!(
            signals[1],
            Signal::ThinkingOnlyEnd {
                step: 3,
                tool_call_in_thinking: true,
                ..
            }
        ));
    }
}
