//! `tx tune probe` through the binaries, against a stand-in `claude`: a script that sends the
//! stand-in endpoint what Claude Code would, so no engine and no model is needed.

mod common_cli;

use common_cli::{Cli, lists_verb, python3_available, tmux_available};
use serde_json::{Value, json};

/// A `claude` that posts one request with its task to `ANTHROPIC_BASE_URL`, a second one with
/// the tool's result when it is answered with a tool call, and exits. Its system prompt says
/// what it was started with: the first line is what the test reads back as a part's label.
const STAND_IN_CLAUDE: &str = r#"exec python3 - "$@" <<'PYTHON'
import json, os, sys, urllib.request

arguments = sys.argv[1:]
after = lambda flag: arguments[arguments.index(flag) + 1]
state = json.load(open(os.path.join(os.environ["CLAUDE_CONFIG_DIR"], ".claude.json")))
trusted = state["projects"][os.getcwd()]["hasTrustDialogAccepted"]
seen = "CLAUDECODE=%s TX_SESSION_ID=%s trusted=%s git=%s" % (
    os.environ.get("CLAUDECODE"), os.environ.get("TX_SESSION_ID"), trusted, os.path.isdir(".git"))
messages = [{"role": "user", "content": [
    {"type": "text", "text": "<system-reminder>\nA reminder of the engine's.\n</system-reminder>"},
    {"type": "text", "text": arguments[-1]},
]}]

def ask():
    body = {
        "model": after("--model"), "max_tokens": 7, "stream": False,
        "system": [{"type": "text", "text": seen + "\n\n" + open(after("--append-system-prompt-file")).read()}],
        "tools": [{"name": name, "description": "A tool."} for name in after("--tools").split(",")],
        "messages": messages,
    }
    request = urllib.request.Request(
        os.environ["ANTHROPIC_BASE_URL"] + "/v1/messages?beta=true", json.dumps(body).encode(),
        {"content-type": "application/json", "user-agent": "stand-in-claude/1"})
    return json.load(urllib.request.urlopen(request))

answer = ask()
if answer["stop_reason"] == "tool_use":
    call = answer["content"][0]
    messages.append({"role": "assistant", "content": [call]})
    messages.append({"role": "user", "content": [{
        "type": "tool_result", "tool_use_id": call["id"],
        "content": open(call["input"]["file_path"]).read(),
    }]})
    ask()
PYTHON"#;

fn available() -> bool {
    tmux_available() && python3_available()
}

#[test]
fn help_lists_tune() {
    let cli = Cli::new();
    assert!(lists_verb(&cli.ok(&["help"]), "tune"));
}

#[test]
fn a_wrong_command_line_is_a_usage_error() {
    let cli = Cli::new();
    for arguments in [
        &["tune"][..],
        &["tune", "measure"],
        &["tune", "probe"],
        &["tune", "probe", "developer", "--loud"],
    ] {
        let error = cli.fails(arguments, 2);
        assert!(error.contains("usage: tx tune probe"), "{error}");
    }
}

#[test]
fn probe_reports_what_the_engine_sends_for_a_definition() {
    if !available() {
        return;
    }
    let cli = Cli::new();
    let path = cli.shim_path(&[("claude", STAND_IN_CLAUDE)]);
    let output = cli.run(
        &[
            "tune",
            "probe",
            "developer",
            "--model",
            "asked-for",
            "--effort",
            "2",
            "--json",
        ],
        // What an agent that calls `tx tune probe` has in its own environment.
        &[
            ("PATH", &path),
            ("CLAUDECODE", "1"),
            ("TX_SESSION_ID", "the-caller"),
        ],
        "",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();

    // The model is the one the engine named in its request: the caller's choice reached it.
    let head = json!([
        report["engine"],
        report["model"],
        report["effort"],
        report["client"]
    ]);
    assert_eq!(
        head,
        json!(["claude", "asked-for", "medium", "stand-in-claude/1"])
    );
    assert_eq!(report["tokens_estimate_method"], "characters / 4.0");
    assert_eq!(report["other_requests"], json!([]));

    let requests = report["requests"].as_array().unwrap();
    let steps: Vec<Value> = requests
        .iter()
        .map(|request| json!([request["kind"], request["step"], request["changed"]]))
        .collect();
    assert_eq!(steps, [json!(["main", 1, null]), json!(["main", 2, []])]);
    assert_eq!(
        requests[0]["settings"],
        json!({ "max_tokens": 7, "stream": false })
    );

    // The engine ran without the caller's own engine's variables, in a git repository its
    // configuration already trusts; the profile in its system prompt is tx's, the task and the
    // stubbed exchange are the probe's.
    let parts: Vec<Value> = requests[1]["parts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|part| json!([part["where"], part["label"], part["owner"]]))
        .collect();
    let expected = json!([
        [
            "system[0][0]",
            "CLAUDECODE=None TX_SESSION_ID=None trusted=True git=True",
            "engine"
        ],
        ["system[0][1]", "stand-in role", "tx"],
        ["tools[Bash]", "Bash", "engine"],
        ["tools[Read]", "Read", "engine"],
        ["tools[Edit]", "Edit", "engine"],
        ["tools[Write]", "Write", "engine"],
        [
            "messages[0].content[0]",
            "A reminder of the engine's.",
            "engine"
        ],
        [
            "messages[0].content[1]",
            "Reply with the single word: ok",
            "probe"
        ],
        ["messages[1].content[0]", "tool call: Read", "probe"],
        ["messages[2].content[0]", "tool result", "probe"],
    ]);
    assert_eq!(Value::Array(parts), expected);
    assert_eq!(requests[1]["parts"][9]["characters"], "probe\n".len());

    // What every step carries is the first request without the task.
    let characters = |value: &Value| value["characters"].as_u64().unwrap();
    assert_eq!(
        characters(&report["fixed"]) + "Reply with the single word: ok".len() as u64,
        characters(&requests[0])
    );

    // Nothing is left behind: no agent, no server of the probe's.
    assert_eq!(cli.ok(&["ls", "--ended"]), cli.ok(&["ls"]));
    let leftovers: Vec<String> = std::fs::read_dir(cli.state())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("tune-probe"))
        .collect();
    assert_eq!(leftovers, Vec::<String>::new());
}

#[test]
fn an_engine_that_exits_without_asking_fails_the_probe_with_its_screen() {
    if !available() {
        return;
    }
    let cli = Cli::new();
    let path = cli.shim_path(&[("claude", "echo 'claude: please log in'")]);
    let output = cli.run(&["tune", "probe", "developer"], &[("PATH", &path)], "");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("tune probe: the engine exited before its turn ended; its screen:"),
        "{stderr}"
    );
    assert!(stderr.contains("claude: please log in"), "{stderr}");
}

#[test]
fn an_unknown_definition_and_an_engine_without_a_stand_in_are_refused() {
    let cli = Cli::new();
    let unknown = cli.fails(&["tune", "probe", "nobody"], 1);
    assert!(unknown.contains("nobody"), "{unknown}");
    assert_eq!(
        cli.fails(&["tune", "probe", "developer", "--engine", "codex"], 1),
        "tx: tune probe: no stand-in for engine codex yet\n"
    );
}
