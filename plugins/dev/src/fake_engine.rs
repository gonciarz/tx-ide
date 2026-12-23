//! Persistent stand-in engine for isolated `tx dev --fake-engine` instances.
//!
//! Speaks the `tx` JSON-line engine protocol over stdin/stdout (invoked as
//! `tx-dev --fake-engine-server`). Default launches stay alive indefinitely via
//! `tx-dev --fake-engine-session` until `tx stop` or `tx dev stop/rm`, while
//! `--option mode=capture` (or `capture=true`) writes `launch.json` and `env.txt`
//! and holds stdin open for tests.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::Path;

use serde_json::{Map, Value, json};

pub const SERVER_FLAG: &str = "--fake-engine-server";
pub const SESSION_FLAG: &str = "--fake-engine-session";
pub const CAPTURE_FLAG: &str = "--fake-engine-capture";

pub fn run_server() -> u8 {
    let Ok(binary) = std::env::current_exe() else {
        eprintln!("tx-dev: cannot locate current executable for fake engine");
        return 1;
    };
    let plugin_data_directory = std::env::var_os("TX_PLUGIN_DATA_DIR")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from);
    if let Some(directory) = &plugin_data_directory {
        let _ = fs::create_dir_all(directory);
        let _ = fs::write(directory.join("pid"), format!("{}\n", std::process::id()));
    }

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if let Some(directory) = &plugin_data_directory
            && let Ok(mut calls_file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(directory.join("calls"))
        {
            let _ = writeln!(calls_file, "{line}");
        }
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = request["method"].as_str().unwrap_or("");
        let response = answer(method, &request["params"], &binary);
        if writeln!(output, "{response}").is_err() || output.flush().is_err() {
            break;
        }
    }
    0
}

pub fn run_session(arguments: &[String]) -> u8 {
    let name = arguments.first().map(String::as_str).unwrap_or("fake");
    let prompt = arguments.get(1).map(String::as_str).unwrap_or("");
    println!("tx dev fake agent: {name}");
    if !prompt.is_empty() {
        println!("prompt: {prompt}");
    }
    println!("persistent fake-engine session (stays alive until tx stop or tx dev rm)");
    let _ = io::stdout().flush();

    // SAFETY: ignoring SIGINT uses the standard POSIX SIG_IGN disposition, while SIGTERM and
    // SIGHUP retain default termination so `tx stop` and `tmux kill-session` end cleanly.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        loop {
            libc::pause();
        }
    }
}

pub fn run_capture(arguments: &[String]) -> u8 {
    let payload = arguments.first().map(String::as_str).unwrap_or("{}");
    if write_atomic(Path::new("launch.json"), format!("{payload}\n").as_bytes()).is_err() {
        return 1;
    }
    let mut environment_text = String::new();
    for (key, value) in std::env::vars() {
        environment_text.push_str(&key);
        environment_text.push('=');
        environment_text.push_str(&value);
        environment_text.push('\n');
    }
    if write_atomic(Path::new("env.txt"), environment_text.as_bytes()).is_err() {
        return 1;
    }
    if let Ok(mut input_file) = fs::File::create("input.txt") {
        let _ = io::copy(&mut io::stdin().lock(), &mut input_file);
    }
    0
}

fn write_atomic(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = target.with_extension(format!(
        "{}.tmp",
        target
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("data")
    ));
    fs::write(&temporary, bytes)?;
    fs::rename(&temporary, target)
}

fn is_capture_mode(options: &Value) -> bool {
    if options["mode"].as_str() == Some("capture") {
        return true;
    }
    match &options["capture"] {
        Value::Bool(enabled) => *enabled,
        Value::String(text) => matches!(text.to_ascii_lowercase().as_str(), "1" | "true"),
        Value::Number(number) => number.as_i64() == Some(1),
        _ => false,
    }
}

fn launch_plan(method: &str, params: &Value, binary: &Path) -> Value {
    let request = &params["request"];
    let session = &request["session"];
    let options = &session["ext"]["fake"];
    let program = binary.to_string_lossy().into_owned();
    if !is_capture_mode(options) {
        let name = session["name"].as_str().unwrap_or("fake");
        let prompt = params["prompt"].as_str().unwrap_or("");
        return json!({
            "program": program,
            "args": [SESSION_FLAG, name, prompt],
        });
    }
    let profile = &request["profile"];
    let disallowed_tools = profile
        .get("disallowed_tools")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let options_value = if options.is_object() {
        options.clone()
    } else {
        json!({})
    };
    let payload = json!({
        "method": method,
        "prompt": params.get("prompt").cloned().unwrap_or(Value::Null),
        "mode": options.get("mode").cloned().unwrap_or(Value::Null),
        "options": options_value,
        "disallowed_tools": disallowed_tools,
        "profile": profile,
    });
    json!({
        "program": program,
        "args": [CAPTURE_FLAG, payload.to_string()],
    })
}

fn answer(method: &str, params: &Value, binary: &Path) -> Value {
    match method {
        "configure" => {
            let mut merged: Map<String, Value> = params["session"]["ext"]["fake"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            if let Some(options) = params["options"].as_object() {
                for (key, value) in options {
                    merged.insert(key.clone(), value.clone());
                }
            }
            json!({ "ok": merged })
        }
        "start" | "resume" | "fork" => json!({ "ok": launch_plan(method, params, binary) }),
        "on_hook" => {
            let update = match params["hook"]["name"].as_str().unwrap_or("") {
                "Stop" => json!({ "state": "idle" }),
                "PermissionRequest" => json!({
                    "state": "waiting",
                    "waiting_on": { "operator": true }
                }),
                "UserPromptSubmit" => json!({ "state": "working" }),
                _ => json!({}),
            };
            json!({ "ok": update })
        }
        "archive" => json!({ "ok": Value::Null }),
        other => json!({
            "error": {
                "kind": "refused",
                "message": format!("fake: no method {other}"),
            }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_launch_uses_persistent_rust_session_and_hooks_update_state() {
        let binary = Path::new("/bin/tx-dev");
        let start = answer(
            "start",
            &json!({
                "prompt": "check layout",
                "request": {
                    "session": { "name": "worker", "ext": {} },
                    "profile": {}
                }
            }),
            binary,
        );
        assert_eq!(start["ok"]["program"], "/bin/tx-dev");
        assert_eq!(
            start["ok"]["args"],
            json!([SESSION_FLAG, "worker", "check layout"])
        );

        assert_eq!(
            answer("on_hook", &json!({ "hook": { "name": "Stop" } }), binary)["ok"]["state"],
            "idle"
        );
        assert_eq!(
            answer(
                "on_hook",
                &json!({ "hook": { "name": "PermissionRequest" } }),
                binary
            )["ok"]["state"],
            "waiting"
        );
        assert_eq!(
            answer(
                "on_hook",
                &json!({ "hook": { "name": "UserPromptSubmit" } }),
                binary
            )["ok"]["state"],
            "working"
        );
    }

    #[test]
    fn capture_mode_uses_capture_entrypoint() {
        let binary = Path::new("/bin/tx-dev");
        let start = answer(
            "start",
            &json!({
                "prompt": "hello",
                "request": {
                    "session": { "name": "probe", "ext": { "fake": { "mode": "capture" } } },
                    "profile": { "disallowed_tools": [] }
                }
            }),
            binary,
        );
        assert_eq!(start["ok"]["program"], "/bin/tx-dev");
        assert_eq!(start["ok"]["args"][0], CAPTURE_FLAG);
    }
}
