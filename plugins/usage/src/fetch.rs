//! Asking each engine for its limits, through what it ships (tested Dec 2026):
//!
//! - claude: the OAuth token Claude Code keeps in the keychain (`Claude Code-credentials`) on
//!   macOS, and elsewhere in `<claude home>/.credentials.json` (the same JSON), sent
//!   to `api.anthropic.com/api/oauth/usage` through `curl` (headers on stdin, never in argv). The
//!   token is only read: Claude Code refreshes it, so an expired one waits for the next claude.
//! - codex: `codex app-server`'s `account/rateLimits/read` over stdio JSON-RPC.
//! - antigravity: `agy usage --json` (its Gemini group), run from the plugin's data directory (agy treats its
//!   working directory as a workspace).
//! - cursor: not used; `cursor-agent` has no usage command.
//!
//! These are vendor endpoints and CLIs, a system boundary: every field may be missing or null.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};
use tx_chat::transcript::clock::parse_iso;

use crate::model::{Engine, Meter, Outcome};

const TIMEOUT: Duration = Duration::from_secs(15);
const CLAUDE_KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
const CLAUDE_CREDENTIALS_FILE: &str = ".credentials.json";
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const ANTIGRAVITY_TOKEN_FILE: &str = ".gemini/antigravity-cli/antigravity-oauth-token";
const ANTIGRAVITY_LOAD_URL: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";
const FIVE_HOURS: f64 = 5.0 * 3600.0;
const WEEK: f64 = 7.0 * 86400.0;

pub fn fetch(engine: Engine, now: f64, data_directory: &Path) -> Outcome {
    match engine {
        Engine::Claude => claude(now),
        Engine::Codex => codex(),
        Engine::Antigravity => antigravity(data_directory),
        Engine::Cursor => Outcome::NotUsed("not used".to_owned()),
    }
}

fn not_installed(program: &str) -> Option<Outcome> {
    (!tx_core::program::on_path(program)).then(|| Outcome::NotUsed("not installed".to_owned()))
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("failed")
        .trim()
        .to_owned()
}

/// `seconds` of a window as its label: `5h`, `weekly`, `30d`.
fn window_label(seconds: f64) -> String {
    let hours = (seconds / 3600.0).round() as i64;
    match hours {
        168 => "weekly".to_owned(),
        hours if hours % 24 == 0 => format!("{}d", hours / 24),
        hours => format!("{hours}h"),
    }
}

/// Claude Code's credentials where it keeps them: the keychain item on macOS, else (and on a Mac
/// whose keychain has none) the file under Claude's home. Only read, never written.
fn claude_credentials() -> Option<Vec<u8>> {
    if cfg!(target_os = "macos")
        && let Ok(output) = Command::new("security")
            .args(["find-generic-password", "-s", CLAUDE_KEYCHAIN_SERVICE, "-w"])
            .stderr(Stdio::null())
            .output()
        && output.status.success()
    {
        return Some(output.stdout);
    }
    std::fs::read(claude_credentials_file(&|name| std::env::var_os(name))?).ok()
}

/// `<claude home>/.credentials.json`, Claude's home being `CLAUDE_CONFIG_DIR`, else `~/.claude`.
fn claude_credentials_file(environment: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let non_empty = |name| environment(name).filter(|value| !value.is_empty());
    let home = non_empty("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| non_empty("HOME").map(|home| PathBuf::from(home).join(".claude")))?;
    Some(home.join(CLAUDE_CREDENTIALS_FILE))
}

fn claude(now: f64) -> Outcome {
    let Some(credentials) = claude_credentials() else {
        return Outcome::NotUsed("not signed in".to_owned());
    };
    let credentials: Value = serde_json::from_slice(&credentials).unwrap_or_default();
    let oauth = &credentials["claudeAiOauth"];
    let Some(token) = oauth["accessToken"].as_str() else {
        return Outcome::NotUsed("not signed in".to_owned());
    };
    if oauth["expiresAt"]
        .as_f64()
        .is_some_and(|expires| expires / 1000.0 <= now)
    {
        return Outcome::Failed("token expired: claude renews it on its next run".to_owned());
    }
    let headers =
        format!("Authorization: Bearer {token}\nanthropic-beta: oauth-2025-04-20\n");
    let (status, body) = match curl(CLAUDE_USAGE_URL, &headers, None) {
        Ok(answer) => answer,
        Err(reason) => return Outcome::Failed(reason),
    };
    match status {
        200 => {}
        401 => return Outcome::Failed("token rejected: claude renews it on its next run".to_owned()),
        429 => return Outcome::Failed("rate limited, asked again in 5m".to_owned()),
        status => return Outcome::Failed(format!("HTTP {status}")),
    }
    let usage: Value = serde_json::from_str(&body).unwrap_or_default();
    Outcome::Meters {
        plan: claude_plan(oauth),
        meters: claude_meters(&usage),
    }
}

/// `max 20x` from the rate-limit tier Claude Code keeps with its token
/// (`default_claude_max_20x`), else the subscription type (`pro`).
fn claude_plan(oauth: &Value) -> Option<String> {
    oauth["rateLimitTier"]
        .as_str()
        .and_then(|tier| tier.strip_prefix("default_claude_"))
        .map(|tier| tier.replace('_', " "))
        .or_else(|| oauth["subscriptionType"].as_str().map(str::to_owned))
}

/// The 5-hour window, then the weekly ones (all models, then each model's own).
pub fn claude_meters(usage: &Value) -> Vec<Meter> {
    let mut meters = Vec::new();
    if let Some(utilization) = usage["five_hour"]["utilization"].as_f64() {
        meters.push(Meter {
            label: "5h".to_owned(),
            used: utilization / 100.0,
            resets_at: usage["five_hour"]["resets_at"].as_str().and_then(parse_iso),
            window: Some(FIVE_HOURS),
        });
    }
    let weekly: Vec<&Value> = usage["limits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|limit| limit["group"] == "weekly")
        .collect();
    if weekly.is_empty()
        && let Some(utilization) = usage["seven_day"]["utilization"].as_f64()
    {
        meters.push(Meter {
            label: "weekly".to_owned(),
            used: utilization / 100.0,
            resets_at: usage["seven_day"]["resets_at"].as_str().and_then(parse_iso),
            window: Some(WEEK),
        });
    }
    for limit in weekly {
        let Some(percent) = limit["percent_precise"]
            .as_f64()
            .or_else(|| limit["percent"].as_f64())
        else {
            continue;
        };
        let label = match limit["scope"]["model"]["display_name"].as_str() {
            Some(model) => format!("weekly · {model}"),
            None => "weekly".to_owned(),
        };
        meters.push(Meter {
            label,
            used: percent / 100.0,
            resets_at: limit["resets_at"].as_str().and_then(parse_iso),
            window: Some(WEEK),
        });
    }
    meters
}

/// `curl` of `url` with `headers` (one per line) on stdin, a GET, or a POST of `body`: the
/// status and the response body.
fn curl(url: &str, headers: &str, body: Option<&str>) -> Result<(u16, String), String> {
    let mut command = Command::new("curl");
    command.args(["-sS", "--max-time", "10", "-w", "\n%{http_code}", "-H", "@-", url]);
    if let Some(body) = body {
        command.args(["-X", "POST", "-d", body]);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("curl: {error}"))?;
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(headers.as_bytes())
        .map_err(|error| format!("curl: {error}"))?;
    let output = child
        .wait_with_output()
        .map_err(|error| format!("curl: {error}"))?;
    if !output.status.success() {
        return Err(first_line(&output.stderr));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let (body, status) = text.rsplit_once('\n').ok_or("curl: no status")?;
    let status = status.parse().map_err(|_| "curl: no status".to_owned())?;
    Ok((status, body.to_owned()))
}

fn codex() -> Outcome {
    if let Some(outcome) = not_installed("codex") {
        return outcome;
    }
    let mut child = match Command::new("codex")
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => return Outcome::Failed(format!("codex app-server: {error}")),
    };
    let answer = codex_rate_limits(&mut child);
    let _ = child.kill();
    let _ = child.wait();
    let answer = match answer {
        Ok(answer) => answer,
        Err(reason) => return Outcome::Failed(reason),
    };
    if let Some(message) = answer["error"]["message"].as_str() {
        if message.contains("authentication required") {
            return Outcome::NotUsed("not signed in".to_owned());
        }
        return Outcome::Failed(message.to_owned());
    }
    let rate_limits = &answer["result"]["rateLimits"];
    Outcome::Meters {
        plan: rate_limits["planType"].as_str().map(str::to_owned),
        meters: codex_meters(rate_limits),
    }
}

/// The `account/rateLimits/read` answer, after the `initialize` handshake.
fn codex_rate_limits(child: &mut std::process::Child) -> Result<Value, String> {
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let (sender, receiver) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str::<Value>(&line)
                && value["id"].is_u64()
                && sender.send(value).is_err()
            {
                return;
            }
        }
    });
    let mut send = |message: Value| {
        writeln!(stdin, "{message}").map_err(|error| format!("codex app-server: {error}"))
    };
    let answer = |id: u64| -> Result<Value, String> {
        loop {
            let message = receiver
                .recv_timeout(TIMEOUT)
                .map_err(|_| "codex app-server: no answer".to_owned())?;
            if message["id"] == id {
                return Ok(message);
            }
        }
    };
    send(json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {"clientInfo": {"name": "tx", "version": env!("CARGO_PKG_VERSION")}}}))?;
    answer(0)?;
    send(json!({"jsonrpc": "2.0", "method": "initialized"}))?;
    send(json!({"jsonrpc": "2.0", "id": 1, "method": "account/rateLimits/read",
        "params": {"excludeResetCreditDetails": true}}))?;
    answer(1)
}

/// `primary` and `secondary`, labelled by their length: which is the 5-hour window depends on
/// the plan.
pub fn codex_meters(rate_limits: &Value) -> Vec<Meter> {
    let mut windows: Vec<&Value> = [&rate_limits["primary"], &rate_limits["secondary"]]
        .into_iter()
        .filter(|window| window["usedPercent"].is_number())
        .collect();
    windows.sort_by_key(|window| window["windowDurationMins"].as_i64());
    windows
        .into_iter()
        .map(|window| Meter {
            label: window["windowDurationMins"]
                .as_f64()
                .map_or_else(|| "window".to_owned(), |minutes| window_label(minutes * 60.0)),
            used: window["usedPercent"].as_f64().unwrap_or_default() / 100.0,
            resets_at: window["resetsAt"].as_f64(),
            window: window["windowDurationMins"]
                .as_f64()
                .map(|minutes| minutes * 60.0),
        })
        .collect()
}

fn antigravity(data_directory: &Path) -> Outcome {
    if let Some(outcome) = not_installed("agy") {
        return outcome;
    }
    let output = Command::new("agy")
        .args(["usage", "--json"])
        .current_dir(data_directory)
        .stdin(Stdio::null())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) => return Outcome::Failed(format!("agy: {error}")),
    };
    if !output.status.success() {
        let reason = first_line(&output.stderr);
        if reason.contains("sign in") {
            return Outcome::NotUsed("not signed in".to_owned());
        }
        return Outcome::Failed(reason);
    }
    let usage: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    Outcome::Meters {
        // After `agy usage`, which renews agy's token when it is due.
        plan: antigravity_plan(),
        meters: antigravity_meters(&usage),
    }
}

/// The Google AI plan (`Google AI Ultra`), from the `loadCodeAssist` call agy makes itself, with
/// agy's token from the file it keeps beside its keychain entry. `paidTier` names a paid plan;
/// `currentTier` stays `free-tier` even then. `None` when anything is missing: the plan is a
/// label, not worth an error.
fn antigravity_plan() -> Option<String> {
    let path = std::env::home_dir()?.join(ANTIGRAVITY_TOKEN_FILE);
    let token: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let access_token = token["token"]["access_token"].as_str()?;
    let headers = format!(
        "Authorization: Bearer {access_token}\nContent-Type: application/json\nUser-Agent: antigravity\n"
    );
    let (status, body) = curl(
        ANTIGRAVITY_LOAD_URL,
        &headers,
        Some(r#"{"metadata":{"ideType":"ANTIGRAVITY"}}"#),
    )
    .ok()?;
    if status != 200 {
        return None;
    }
    let answer: Value = serde_json::from_str(&body).ok()?;
    if let Some(name) = answer["paidTier"]["name"].as_str() {
        return Some(name.to_owned());
    }
    match answer["currentTier"]["id"].as_str()? {
        "free-tier" => Some("free".to_owned()),
        _ => answer["currentTier"]["name"].as_str().map(str::to_owned),
    }
}

/// One meter per bucket of the Gemini group: `Gemini 5h`, `Gemini weekly`. The other group
/// (Claude and GPT through Antigravity) is not shown: those models are not used here.
pub fn antigravity_meters(usage: &Value) -> Vec<Meter> {
    let mut meters = Vec::new();
    for group in usage["command"]["data"]["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|group| group["name"].as_str().is_some_and(|name| name.starts_with("Gemini")))
    {
        let name = group["name"].as_str().unwrap_or("models");
        let name = name
            .strip_suffix(" Models")
            .or_else(|| name.strip_suffix(" models"))
            .unwrap_or(name);
        let mut buckets: Vec<&Value> = group["buckets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|bucket| bucket["remaining_fraction"].is_number())
            .collect();
        // The short window first, as for the other engines.
        buckets.sort_by_key(|bucket| bucket["window"] != "5h");
        for bucket in buckets {
            meters.push(Meter {
                label: format!("{name} {}", bucket["window"].as_str().unwrap_or("window")),
                used: 1.0 - bucket["remaining_fraction"].as_f64().unwrap_or(1.0),
                // An unused bucket resets at the epoch: nothing pending.
                resets_at: bucket["reset_time"]
                    .as_str()
                    .and_then(parse_iso)
                    .filter(|at| *at > 0.0),
                window: match bucket["window"].as_str() {
                    Some("5h") => Some(FIVE_HOURS),
                    Some("weekly") => Some(WEEK),
                    _ => None,
                },
            });
        }
    }
    meters
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_keeps_its_credentials_file_in_its_home() {
        let environment = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            }
        };
        assert_eq!(
            claude_credentials_file(&environment(&[("HOME", "/h")])),
            Some(PathBuf::from("/h/.claude/.credentials.json"))
        );
        assert_eq!(
            claude_credentials_file(&environment(&[("HOME", "/h"), ("CLAUDE_CONFIG_DIR", "/c")])),
            Some(PathBuf::from("/c/.credentials.json"))
        );
        assert_eq!(
            claude_credentials_file(&environment(&[("HOME", "/h"), ("CLAUDE_CONFIG_DIR", "")])),
            Some(PathBuf::from("/h/.claude/.credentials.json"))
        );
        assert_eq!(claude_credentials_file(&environment(&[])), None);
    }
}
