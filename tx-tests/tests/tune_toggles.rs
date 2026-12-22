//! `tx tune ls | set | apply | discard` through the binaries: a change is pending until it is
//! applied, an agent's goes to its record and a definition's to the operator's file.

use serde_json::{Value, json};
use tx_tests::Cli;

/// `[name, on, source, pending]` of every toggle.
fn toggles(cli: &Cli, target: &[&str]) -> Value {
    let listing: Value =
        serde_json::from_str(&cli.ok(&[&["tune", "ls"], target, &["--json"]].concat())).unwrap();
    listing["toggles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|toggle| {
            json!([
                toggle["name"],
                toggle["on"],
                toggle["source"],
                toggle["pending"]
            ])
        })
        .collect()
}

#[test]
fn a_toggle_is_pending_until_applied_to_the_agent_or_the_definition() {
    if !tx_tests::tmux_available() {
        return;
    }
    let cli = Cli::new();
    let definition = cli.state().join("harness/agents/lean.md");
    std::fs::write(
        &definition,
        "---\nname: lean\ndescription: d\ntools: Bash, Agent, WebFetch\nroles: [COMMON]\n---\nLean.\n",
    )
    .unwrap();
    let repository = cli.repository("w");
    let path = cli.fake_claude_path();
    let created = cli.run(
        &[
            "create",
            "a",
            "--cwd",
            repository.to_str().unwrap(),
            "--prompt",
            "go",
            "--agent",
            "lean",
        ],
        &[("PATH", path.as_str())],
        "",
    );
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let id = String::from_utf8_lossy(&created.stdout).trim().to_owned();

    // What the definition does not list is off, and an agent cannot switch it on.
    assert_eq!(
        toggles(&cli, &["a"]),
        json!([
            ["subagents", true, "default", null],
            ["ask-user", false, "definition", null],
            ["web", true, "default", null],
            ["git-context", true, "default", null],
            ["thinking", true, "default", null],
            ["attribution-header", true, "default", null],
        ])
    );
    let refused = cli.fails(&["tune", "set", "a", "ask-user", "on"], 1);
    assert!(
        refused.contains("ask-user is off in the definition lean"),
        "{refused}"
    );
    assert!(
        cli.fails(&["tune", "set", "a", "sub", "off"], 1)
            .contains("no toggle sub")
    );
    cli.fails(&["tune", "set", "a", "web"], 2);

    // A change is only recorded, with who asked: the operator, or the agent whose session
    // the command runs in. Setting a toggle to what it is drops the pending change.
    cli.ok(&["tune", "set", "a", "subagents", "off"]);
    let asked = cli.run(
        &["tune", "set", "a", "web", "off"],
        &[("TX_SESSION_ID", id.as_str())],
        "",
    );
    assert!(asked.status.success());
    cli.ok(&["tune", "set", "a", "git-context", "off"]);
    cli.ok(&["tune", "set", "a", "git-context", "on"]);
    assert_eq!(
        toggles(&cli, &["a"]),
        json!([
            ["subagents", true, "default", { "on": false, "by": "operator" }],
            ["ask-user", false, "definition", null],
            ["web", true, "default", { "on": false, "by": "a" }],
            ["git-context", true, "default", null],
            ["thinking", true, "default", null],
            ["attribution-header", true, "default", null],
        ])
    );
    let shown: Value = serde_json::from_str(&cli.ok(&["show", "a"])).unwrap();
    assert_eq!(shown["definition"], json!({ "agent": "lean" }));

    let applied = cli.ok(&["tune", "apply", "a"]);
    assert!(
        applied.starts_with(
            "subagents off for a (asked by operator); applies at the next launch\n\
             web off for a (asked by a); applies at the next launch\n"
        ),
        "{applied}"
    );
    let shown: Value = serde_json::from_str(&cli.ok(&["show", "a"])).unwrap();
    assert_eq!(
        shown["definition"]["disallowed_tools"],
        json!(["Agent", "WebFetch", "WebSearch"])
    );
    assert_eq!(shown["state"], "starting", "applying restarts nothing");
    cli.ok(&["tune", "set", "a", "web", "on"]);
    cli.ok(&["tune", "apply", "a"]);
    assert_eq!(
        toggles(&cli, &["a"])[0],
        json!(["subagents", false, "agent", null])
    );
    assert_eq!(
        toggles(&cli, &["a"])[2],
        json!(["web", true, "default", null])
    );

    // A definition's change is the operator's to apply; it lands in the file, and every agent
    // of the definition sees it.
    cli.ok(&["tune", "set", "--definition", "lean", "git-context", "off"]);
    let refused = cli.run(
        &["tune", "apply", "--definition", "lean"],
        &[("TX_SESSION_ID", id.as_str())],
        "",
    );
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("the operator's to apply, not a's"));
    cli.ok(&["tune", "apply", "--definition", "lean"]);
    assert_eq!(
        std::fs::read_to_string(&definition).unwrap(),
        "---\nname: lean\ndescription: d\ntools: Bash, Agent, WebFetch\nroles: [COMMON]\n\
         env: {\"CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS\":\"1\"}\n---\nLean.\n"
    );
    assert_eq!(
        toggles(&cli, &["--definition", "lean"])[3],
        json!(["git-context", false, "definition", null])
    );
    assert_eq!(
        toggles(&cli, &["a"])[3],
        json!(["git-context", false, "definition", null])
    );

    // The definition switches back on what it switched off, not a tool it never listed; and
    // an apply with nothing pending writes nothing.
    cli.ok(&["tune", "set", "--definition", "lean", "git-context", "on"]);
    cli.ok(&["tune", "apply", "--definition", "lean"]);
    let text = std::fs::read_to_string(&definition).unwrap();
    assert!(text.contains("\nenv: {}\n"), "{text}");
    let refused = cli.fails(
        &["tune", "set", "--definition", "lean", "ask-user", "on"],
        1,
    );
    assert!(
        refused.contains("lean.md does not list the tools of ask-user"),
        "{refused}"
    );
    cli.ok(&["tune", "apply", "--definition", "lean"]);
    assert_eq!(std::fs::read_to_string(&definition).unwrap(), text);

    cli.ok(&["tune", "set", "--definition", "lean", "subagents", "off"]);
    cli.ok(&["tune", "discard", "--definition", "lean"]);
    assert_eq!(
        toggles(&cli, &["--definition", "lean"])[0],
        json!(["subagents", true, "default", null])
    );
}

/// The screen's `R` on an idle agent: its pending change is applied, and the agent runs again
/// under the same record — running in the record too, not only in tmux.
#[test]
fn the_screen_applies_and_respawns_an_idle_agent() {
    if !(tx_tests::tmux_available() && tx_tests::python3_available()) {
        return;
    }
    let cli = Cli::new();
    let repository = cli.repository("w");
    // Like Claude Code, the stand-in runs its `SessionEnd` hook when its session is killed, a
    // while after the signal: by then a quick respawn has already started the next process.
    let path = cli.shim_path(&[(
        "claude",
        r#"previous=; for word; do [ "$previous" = --settings ] && settings=$word; previous=$word; done
hook=$(printf '%s' "$settings" | python3 -c 'import json, sys; print(json.load(sys.stdin)["hooks"]["SessionEnd"][0]["hooks"][0]["command"])')
trap 'sleep 0.7; echo "{\"hook_event_name\": \"SessionEnd\", \"reason\": \"other\"}" | sh -c "$hook"; exit 0' HUP
echo "$@" > launched.txt
while :; do sleep 0.1; done"#,
    )]);
    std::fs::write(
        cli.state().join("harness/agents/lean.md"),
        "---\nname: lean\ndescription: d\ntools: Bash, Agent\nroles: [COMMON]\n---\n",
    )
    .unwrap();
    let created = cli.run(
        &[
            "create",
            "a",
            "--cwd",
            repository.to_str().unwrap(),
            "--prompt",
            "go",
            "--agent",
            "lean",
        ],
        &[("PATH", path.as_str())],
        "",
    );
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let id = String::from_utf8_lossy(&created.stdout).trim().to_owned();
    // Idle, as its engine's hook would have said.
    let record = tx_tests::record_path(&cli, &id);
    let idle = std::fs::read_to_string(&record)
        .unwrap()
        .replace("\"starting\"", "\"idle\"");
    std::fs::write(&record, idle).unwrap();
    cli.ok(&["tune", "set", "a", "subagents", "off"]);

    let screen = format!(
        "PATH='{path}' '{}' {} {} tune ui a",
        tx_tests::tx_bin().display(),
        cli.arguments(),
        cli.role_flags()
            .iter()
            .map(|word| word.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    );
    let started = cli.tmux(&[
        "new-session",
        "-d",
        "-s",
        "ui",
        "-x",
        "110",
        "-y",
        "34",
        &screen,
    ]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    assert!(cli.wait_for(5, || {
        cli.tmux_out(&["capture-pane", "-p", "-t", "ui"])
            .contains("subagents")
    }));
    let launched = tx_tests::cwd_of(&cli, "a").join("launched.txt");
    assert!(
        cli.wait_for(5, || launched.is_file()),
        "initial launch never wrote launched.txt: {}",
        cli.tmux_out(&["capture-pane", "-p", "-t", "a"])
    );
    std::fs::remove_file(&launched).unwrap();
    cli.tmux(&["send-keys", "-t", "ui", "R"]);

    assert!(
        cli.wait_for(10, || launched.is_file()),
        "{}",
        cli.tmux_out(&["capture-pane", "-p", "-t", "ui"])
    );
    assert!(
        std::fs::read_to_string(&launched)
            .unwrap()
            .contains("--disallowedTools Agent"),
        "the respawned agent has the applied change"
    );
    // Long enough for the first process's hook to have arrived.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert_eq!(tx_tests::state_of(&cli, "a"), "starting");
    assert!(cli.tmux(&["has-session", "-t", "=a"]).status.success());
    cli.tmux(&["kill-session", "-t", "ui"]);
}
