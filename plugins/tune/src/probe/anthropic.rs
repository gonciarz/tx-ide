//! Anthropic's Messages API as Claude Code speaks it: where Claude Code is pointed, what it is
//! answered, and how one of its requests divides into parts. The only protocol `probe` stands in
//! for so far; the rest of `probe` does not know it.
//!
//! Every engine that runs Claude Code speaks it, whichever server the engine means it for: the
//! redirect goes over the engine's own address and credential.

use std::path::Path;

use serde_json::{Map, Value, json};
use tx_core::engine::EngineKind;

use super::Exchange;
use super::recorder::{Recorded, Response};
use super::report::{Group, Owner, Part, Split};

/// The engines that run Claude Code, by kind: Anthropic's own, and the one for a local server.
const KINDS: [&str; 2] = ["claude", "neywa"];
const MESSAGES_PATH: &str = "/v1/messages";
/// Never a real credential: the endpoint is the probe's own.
const TOKEN: &str = "tx-tune-probe";
/// The body fields that are the request's text, and the one that only identifies the caller.
const NOT_SETTINGS: [&str; 5] = ["system", "tools", "messages", "metadata", "model"];
/// The tools the stub may call, most harmless first.
const HARMLESS_TOOLS: [&str; 2] = ["Read", "Bash"];

/// Whether `engine` runs Claude Code: this stand-in can answer it, and what is Claude Code's own
/// (a variable it reads) holds for it.
pub fn speaks(engine: EngineKind) -> bool {
    KINDS.contains(&engine.as_str())
}

/// The environment that points Claude Code at `endpoint`, with a configuration directory of its
/// own under `scratch`, so that nothing of the operator's is read, written or sent. Its state
/// file says the first run is done and the working directory is trusted: all an interactive
/// start asks about.
pub fn redirect(
    endpoint: &str,
    scratch: &Path,
    working_directory: &Path,
) -> std::io::Result<Vec<(String, String)>> {
    let configuration = scratch.join("claude-config");
    std::fs::create_dir_all(&configuration)?;
    let state = json!({
        "hasCompletedOnboarding": true,
        "projects": { working_directory.to_string_lossy(): { "hasTrustDialogAccepted": true } },
    });
    std::fs::write(configuration.join(".claude.json"), state.to_string())?;
    Ok(vec![
        (
            "CLAUDE_CONFIG_DIR".to_owned(),
            configuration.to_string_lossy().into_owned(),
        ),
        ("ANTHROPIC_BASE_URL".to_owned(), endpoint.to_owned()),
        ("ANTHROPIC_AUTH_TOKEN".to_owned(), TOKEN.to_owned()),
        // A key from `config.yaml` or the engine's plan would be a second, real credential.
        ("ANTHROPIC_API_KEY".to_owned(), String::new()),
    ])
}

/// The stub's answer. The first request that carries the task gets a call of a harmless tool,
/// when one is on offer (`Read` on `readable_file`, else `Bash` with `true`), so that the engine
/// sends a second step. Every other request to the model gets the word `ok`; anything else is
/// not found.
pub fn answer(request: &Recorded, readable_file: &Path, exchange: &mut Exchange) -> Response {
    let Some(body) = messages_body(request) else {
        return Response {
            status: 404,
            content_type: "application/json",
            body: json!({
                "type": "error",
                "error": { "type": "not_found_error", "message": "tx tune probe: a stand-in" },
            })
            .to_string()
            .into_bytes(),
        };
    };
    let carries_task = split_body(&body, "").iter().any(Part::is_task);
    let offered = |name: &str| {
        body["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == name))
    };
    let call = HARMLESS_TOOLS
        .into_iter()
        .find(|tool| carries_task && exchange.tool_called.is_none() && offered(tool));
    let block = match call {
        Some("Read") => json!({
            "type": "tool_use", "id": "toolu_probe", "name": "Read",
            "input": { "file_path": readable_file.to_string_lossy() },
        }),
        Some(tool) => json!({
            "type": "tool_use", "id": "toolu_probe", "name": tool,
            "input": { "command": "true" },
        }),
        None => json!({ "type": "text", "text": "ok" }),
    };
    match call {
        Some(tool) => exchange.tool_called = Some(tool.to_owned()),
        None => exchange.turn_ended |= carries_task,
    }
    let stop_reason = if call.is_some() {
        "tool_use"
    } else {
        "end_turn"
    };
    let model = body["model"].clone();
    if body["stream"] == true {
        Response {
            status: 200,
            content_type: "text/event-stream",
            body: stream(&model, &block, stop_reason).into_bytes(),
        }
    } else {
        Response {
            status: 200,
            content_type: "application/json",
            body: message(&model, vec![block], stop_reason, 1)
                .to_string()
                .into_bytes(),
        }
    }
}

/// A request to the model as its parts, what is found of `profile` in it being tx's; `None` for
/// anything else the engine asked the endpoint.
pub fn split(request: &Recorded, profile: &str) -> Option<Split> {
    let body = messages_body(request)?;
    let mut settings: Map<String, Value> = body
        .as_object()?
        .iter()
        .filter(|(key, _)| !NOT_SETTINGS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if let Some(betas) = request.header("anthropic-beta") {
        let betas: Vec<Value> = betas.split(',').map(|beta| beta.trim().into()).collect();
        settings.insert("betas".to_owned(), betas.into());
    }
    Some(Split {
        model: body["model"].as_str().map(str::to_owned),
        client: request.header("user-agent").map(str::to_owned),
        settings,
        parts: split_body(&body, profile),
    })
}

/// The body of a request to the model: a `POST` of JSON to the messages path.
fn messages_body(request: &Recorded) -> Option<Value> {
    if request.method != "POST" || request.path() != MESSAGES_PATH {
        return None;
    }
    serde_json::from_slice::<Value>(&request.body)
        .ok()
        .filter(Value::is_object)
}

/// A message as the API returns it whole.
fn message(model: &Value, content: Vec<Value>, stop_reason: &str, output_tokens: u64) -> Value {
    json!({
        "id": "msg_probe", "type": "message", "role": "assistant", "model": model,
        "content": content, "stop_reason": stop_reason, "stop_sequence": null,
        "usage": { "input_tokens": 0, "output_tokens": output_tokens },
    })
}

/// The same message as the events of a stream. The usage is zero: the stub measures nothing.
fn stream(model: &Value, block: &Value, stop_reason: &str) -> String {
    let (start, delta) = if block["type"] == "tool_use" {
        (
            json!({ "type": "tool_use", "id": block["id"], "name": block["name"], "input": {} }),
            json!({ "type": "input_json_delta", "partial_json": block["input"].to_string() }),
        )
    } else {
        (
            json!({ "type": "text", "text": "" }),
            json!({ "type": "text_delta", "text": block["text"] }),
        )
    };
    let events = [
        json!({ "type": "message_start", "message": message(model, Vec::new(), "", 0) }),
        json!({ "type": "content_block_start", "index": 0, "content_block": start }),
        json!({ "type": "content_block_delta", "index": 0, "delta": delta }),
        json!({ "type": "content_block_stop", "index": 0 }),
        json!({
            "type": "message_delta",
            "delta": { "stop_reason": stop_reason, "stop_sequence": null },
            "usage": { "output_tokens": 1 },
        }),
        json!({ "type": "message_stop" }),
    ];
    events
        .iter()
        .map(|event| {
            let mut event = event.clone();
            if event["type"] == "message_start" {
                event["message"]["stop_reason"] = Value::Null;
            }
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

/// The parts of a body, in its own order: the system blocks, the tools, the messages' blocks.
fn split_body(body: &Value, profile: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    match &body["system"] {
        Value::String(text) => system_parts(&mut parts, "system".to_owned(), text, profile),
        Value::Array(blocks) => {
            for (index, block) in blocks.iter().enumerate() {
                let text = block["text"].as_str().unwrap_or_default();
                system_parts(&mut parts, format!("system[{index}]"), text, profile);
            }
        }
        _ => {}
    }
    for tool in body["tools"].as_array().into_iter().flatten() {
        let name = tool["name"]
            .as_str()
            .or(tool["type"].as_str())
            .unwrap_or_default();
        parts.push(
            Part::new(format!("tools[{name}]"), Group::Tools, tool.to_string())
                .label(name)
                .deferred(tool["defer_loading"] == true),
        );
    }
    for (index, message) in body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let role = message["role"].as_str().unwrap_or_default();
        let location = format!("messages[{index}]");
        match &message["content"] {
            Value::String(text) => {
                parts.push(Part::new(location, Group::Messages, text.as_str()).role(role));
            }
            Value::Array(blocks) => {
                for (block_index, block) in blocks.iter().enumerate() {
                    let location = format!("{location}.content[{block_index}]");
                    parts.push(block_part(location, block).role(role));
                }
            }
            _ => {}
        }
    }
    parts
}

/// A system block; one that holds the profile is three parts: what the engine put before it,
/// the profile, and what came after.
fn system_parts(parts: &mut Vec<Part>, location: String, text: &str, profile: &str) {
    let found = (!profile.is_empty())
        .then(|| text.split_once(profile))
        .flatten();
    let Some((before, after)) = found else {
        parts.push(Part::new(location, Group::System, text));
        return;
    };
    let pieces = [
        (before, Owner::Engine),
        (profile, Owner::Tx),
        (after, Owner::Engine),
    ];
    for (index, (piece, owner)) in pieces.into_iter().enumerate() {
        if !piece.is_empty() {
            let location = format!("{location}[{index}]");
            parts.push(Part::new(location, Group::System, piece).owner(owner));
        }
    }
}

/// A block of a message: a text as it reads, a tool's result as its text, anything else (a tool
/// call, an image) as the JSON it is sent as.
fn block_part(location: String, block: &Value) -> Part {
    match block["type"].as_str() {
        Some("text") => Part::new(
            location,
            Group::Messages,
            block["text"].as_str().unwrap_or_default(),
        ),
        Some("tool_result") => {
            let text = match &block["content"] {
                Value::String(text) => text.clone(),
                Value::Array(blocks) => blocks
                    .iter()
                    .map(|inner| match inner["text"].as_str() {
                        Some(text) => text.to_owned(),
                        None => inner.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                other => other.to_string(),
            };
            Part::new(location, Group::Messages, text).label("tool result")
        }
        kind => Part::new(location, Group::Messages, block.to_string()).label(match kind {
            Some("tool_use") => format!("tool call: {}", block["name"].as_str().unwrap_or("")),
            Some(kind) => kind.to_owned(),
            None => String::new(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::launch::TASK;
    use crate::probe::report::{Kind, build, render};

    const PROFILE: &str = "# COMMON\nBe concise.";

    fn post(body: &Value) -> Recorded {
        Recorded {
            method: "POST".to_owned(),
            target: "/v1/messages?beta=true".to_owned(),
            headers: vec![
                ("user-agent".to_owned(), "claude-cli/9.9".to_owned()),
                ("anthropic-beta".to_owned(), "one, two".to_owned()),
            ],
            body: body.to_string().into_bytes(),
        }
    }

    fn first_step() -> Value {
        json!({
            "model": "claude-test",
            "max_tokens": 128_000,
            "stream": true,
            "metadata": { "user_id": "someone" },
            "system": [
                { "type": "text", "text": "billing header" },
                { "type": "text", "text": format!("You are an agent.\n\n{PROFILE}") },
            ],
            "tools": [
                { "name": "Bash", "description": "Runs a command." },
                { "name": "Read", "description": "Reads a file." },
                { "name": "Deferred", "defer_loading": true },
            ],
            "messages": [
                { "role": "user", "content": [
                    { "type": "text", "text": "<system-reminder>\ngit status: clean\n</system-reminder>" },
                    { "type": "text", "text": TASK },
                ] },
                { "role": "system", "content": "# Environment\nYou are in /work." },
            ],
        })
    }

    fn second_step() -> Value {
        let mut body = first_step();
        let messages = body["messages"].as_array_mut().unwrap();
        // Claude Code sends the same text in another form on the next step.
        messages[1]["content"] =
            json!([{ "type": "text", "text": "# Environment\nYou are in /work." }]);
        messages.push(json!({ "role": "assistant", "content": [
            { "type": "tool_use", "id": "toolu_probe", "name": "Read", "input": { "file_path": "/work/probe.txt" } },
        ] }));
        messages.push(json!({ "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "toolu_probe", "content": "1\tprobe" },
        ] }));
        body
    }

    fn naming() -> Value {
        json!({
            "model": "claude-small",
            "stream": false,
            "system": "You are naming a coding session so that it can be found again.",
            "messages": [{ "role": "user", "content": format!("<session>\n{TASK}\n</session>") }],
        })
    }

    fn events(response: &Response) -> Vec<Value> {
        String::from_utf8(response.body.clone())
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    }

    #[test]
    fn the_task_is_answered_with_a_harmless_tool_call_then_with_the_end_of_the_turn() {
        let readable = Path::new("/work/probe.txt");
        let mut exchange = Exchange::default();
        let sent = events(&answer(&post(&first_step()), readable, &mut exchange));
        assert_eq!(sent[0]["message"]["stop_reason"], Value::Null);
        assert_eq!(sent[1]["content_block"]["name"], "Read");
        assert_eq!(
            sent[2]["delta"]["partial_json"],
            "{\"file_path\":\"/work/probe.txt\"}"
        );
        assert_eq!(sent[4]["delta"]["stop_reason"], "tool_use");
        assert_eq!(exchange.tool_called.as_deref(), Some("Read"));
        assert!(!exchange.turn_ended);

        let sent = events(&answer(&post(&second_step()), readable, &mut exchange));
        assert_eq!(
            sent[2]["delta"],
            json!({ "type": "text_delta", "text": "ok" })
        );
        assert_eq!(sent[4]["delta"]["stop_reason"], "end_turn");
        assert!(exchange.turn_ended);

        // Without `Read` it is `Bash`; a side request is answered whole and changes nothing;
        // what is not a request to the model is not found.
        let mut body = first_step();
        body["tools"].as_array_mut().unwrap().remove(1);
        let mut exchange = Exchange::default();
        let sent = events(&answer(&post(&body), readable, &mut exchange));
        assert_eq!(sent[2]["delta"]["partial_json"], "{\"command\":\"true\"}");
        let mut exchange = Exchange::default();
        let whole = answer(&post(&naming()), readable, &mut exchange);
        let whole: Value = serde_json::from_slice(&whole.body).unwrap();
        assert_eq!(whole["content"], json!([{ "type": "text", "text": "ok" }]));
        assert_eq!(exchange, Exchange::default());
        let mut counting = post(&naming());
        counting.target = "/v1/messages/count_tokens".to_owned();
        assert_eq!(answer(&counting, readable, &mut exchange).status, 404);
        assert!(split(&counting, PROFILE).is_none());
    }

    #[test]
    fn the_report_divides_each_request_and_says_what_every_step_carries() {
        let mut hello = post(&json!({}));
        hello.method = "HEAD".to_owned();
        hello.target = "/api/hello".to_owned();
        let served = [
            (hello, 404),
            (post(&naming()), 200),
            (post(&first_step()), 200),
            (post(&second_step()), 200),
        ];
        let report = build(
            "developer",
            "claude",
            Some("high".to_owned()),
            served
                .iter()
                .map(|(request, status)| (request, *status, split(request, PROFILE))),
            vec!["a note".to_owned()],
        );

        let kinds: Vec<(usize, Kind, Option<usize>)> = report
            .requests
            .iter()
            .map(|request| (request.index, request.kind, request.step))
            .collect();
        assert_eq!(
            kinds,
            [
                (2, Kind::Side, None),
                (3, Kind::Main, Some(1)),
                (4, Kind::Main, Some(2))
            ]
        );
        let first = &report.requests[1];
        assert_eq!(
            Value::Object(first.settings.clone()),
            json!({ "max_tokens": 128_000, "stream": true, "betas": ["one", "two"] })
        );
        let parts: Vec<(&str, Owner, u64)> = first
            .parts
            .iter()
            .map(|part| (part.location.as_str(), part.owner, part.characters))
            .collect();
        assert_eq!(
            parts,
            [
                ("system[0]", Owner::Engine, 14),
                ("system[1][0]", Owner::Engine, 19),
                ("system[1][1]", Owner::Tx, 20),
                ("tools[Bash]", Owner::Engine, 47),
                ("tools[Read]", Owner::Engine, 45),
                ("tools[Deferred]", Owner::Engine, 40),
                ("messages[0].content[0]", Owner::Engine, 54),
                ("messages[0].content[1]", Owner::Probe, 30),
                ("messages[1]", Owner::Engine, 31),
            ]
        );
        // The same text in another form is unchanged; the stubbed exchange is the probe's.
        let second = &report.requests[2];
        assert_eq!(second.changed, Some(Vec::new()));
        assert_eq!(second.added_characters, Some(99));
        assert!(
            second.parts[9..]
                .iter()
                .all(|part| part.owner == Owner::Probe)
        );

        let expected = "\
developer · claude · claude-test · effort high · claude-cli/9.9
4 requests: 2 main (2 steps), 1 side, 1 other

every step carries                 characters  share  ~tokens
tools (3)                                 132    49%      ~33
  Bash                                     47    17%      ~12
  Read                                     45    17%      ~11
  Deferred (deferred)                      40    15%      ~10
user message: git status: clean            54    20%      ~14
engine system prompt (2 parts)             33    12%       ~8
system message: # Environment              31    11%       ~8
tx profile (roles and definition)          20     7%       ~5
total                                     270   100%      ~68
step 2: everything before it unchanged; 99 characters added
sent with: max_tokens 128000 · stream true · betas 2

side requests
  2  claude-small  You are naming a coding session so that it can be found aga…  113  ~28

other requests
  1  HEAD /api/hello (answered 404)

~tokens are an estimate";
        let text = render(&report);
        assert!(text.starts_with(expected), "{text}");
        assert!(text.ends_with("note: a note\n"), "{text}");
    }

    #[test]
    fn a_step_that_changes_an_earlier_part_names_it() {
        let mut changed = second_step();
        changed["system"][0]["text"] = json!("billing header 2");
        let served = [post(&first_step()), post(&changed)];
        let report = build(
            "developer",
            "claude",
            None,
            served
                .iter()
                .map(|request| (request, 200, split(request, PROFILE))),
            Vec::new(),
        );
        assert_eq!(
            report.requests[1].changed,
            Some(vec!["system[0]".to_owned()])
        );
    }
}
