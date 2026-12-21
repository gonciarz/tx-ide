//! Agent state end to end through the binaries: `txi hook <Event>` feeds `TxCore::hook` through
//! the stand-in engine, and `ls` / `show` read the resulting state.

mod common_cli;

use std::process::Output;

use common_cli::Cli;
use serde_json::Value;

impl Cli {
    fn show(&self, name: &str) -> Value {
        serde_json::from_str(&self.ok(&["show", name])).unwrap()
    }
    fn state_of(&self, name: &str) -> Value {
        self.show(name)["state"].clone()
    }
    fn txi_hook(&self, event: &str, id: &str, stdin: &str) -> Output {
        self.txi(&["hook", event], &[("TX_SESSION_ID", id)], stdin)
    }
    fn state_log(&self) -> Vec<String> {
        std::fs::read_to_string(self.state().join("log.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|line| line["type"] == "state-changed")
            .map(|line| line["msg"].as_str().unwrap().to_owned())
            .collect()
    }
}

#[test]
fn the_wired_hooks_move_an_agent_session() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let id = cli.create("a");
    assert_eq!(cli.state_of("a"), "starting");

    assert!(cli.txi_hook("Stop", &id, "{}").status.success());
    assert_eq!(cli.state_of("a"), "idle");
    assert_eq!(cli.show("a").get("waiting_on"), None);

    assert!(cli.txi_hook("UserPromptSubmit", &id, "{}").status.success());
    assert_eq!(cli.state_of("a"), "working");
    assert_eq!(cli.show("a").get("waiting_on"), None);

    assert!(
        cli.txi_hook("PermissionRequest", &id, "{}")
            .status
            .success()
    );
    assert_eq!(cli.state_of("a"), "waiting", "stopped on the operator");
    assert_eq!(cli.show("a")["waiting_on"], serde_json::json!({"operator": true}));
    assert!(
        cli.ok(&["ls"])
            .starts_with(&format!("{id}\ta\twaiting · needs you\t")),
        "ls displays waiting · needs you"
    );
    let listing: Value = serde_json::from_str(&cli.ok(&["ls", "--json"])).unwrap();
    assert_eq!(listing[0]["state"], "waiting");
    assert_eq!(
        listing[0]["waiting_on"],
        serde_json::json!({"operator": true})
    );
    // A second waiting hook while already waiting produces no duplicate transition.
    assert!(
        cli.txi_hook("PermissionRequest", &id, "{}")
            .status
            .success()
    );

    assert!(cli.txi_hook("UserPromptSubmit", &id, "{}").status.success());
    assert_eq!(cli.state_of("a"), "working");
    assert!(cli.txi_hook("Stop", &id, "not json").status.success());
    assert_eq!(cli.state_of("a"), "idle");
    assert_eq!(cli.show("a").get("waiting_on"), None);

    assert_eq!(
        cli.state_log(),
        [
            "starting → idle",
            "idle → working",
            "working → waiting · needs you",
            "waiting · needs you → working",
            "working → idle"
        ]
    );

    cli.ok(&["stop", "a"]);
    assert_eq!(cli.state_of("a"), "ended");
    assert!(cli.txi_hook("UserPromptSubmit", &id, "{}").status.success());
    assert_eq!(cli.state_of("a"), "ended", "a hook after the end is stale");
}

#[test]
fn not_ours_exits_zero_and_writes_nothing() {
    require_tmux!();
    require_python3!();
    let cli = Cli::with_fake_engine();
    let id = cli.create("a");
    let before = cli.show("a");
    let output = cli.txi(&["hook", "Stop"], &[], "");
    assert!(output.status.success(), "no TX_SESSION_ID");
    let output = cli.txi_hook("Stop", "0f6b3b8a-1111-4222-8333-444444444444", "");
    assert!(output.status.success(), "unknown session");
    let output = cli.txi_hook("Stop", "not an id", "");
    assert!(output.status.success(), "malformed id");
    let output = cli.txi_hook("NoSuchEvent", &id, "[1, 2]");
    assert!(output.status.success(), "unknown event, odd payload");
    let output = cli.txi(&["hook", "Stop", "extra"], &[("TX_SESSION_ID", "nope")], "");
    assert!(output.status.success(), "extra arguments");
    assert_eq!(cli.show("a"), before);
}

#[test]
fn hooks_are_internal_to_txi() {
    let cli = Cli::new();
    let help = cli.ok(&["help"]);
    let body: String = help
        .lines()
        .filter(|line| !line.starts_with("Config file here:"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !body.contains("hook EVENT") && !body.contains("txi"),
        "{help}"
    );
    let usage = cli.txi(&[], &[], "");
    assert_eq!(usage.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&usage.stderr).contains("usage: txi hook <Event>"));
    assert_eq!(cli.txi(&["bogus"], &[], "").status.code(), Some(2));
}
