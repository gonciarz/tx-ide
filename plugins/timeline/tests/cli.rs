//! `tx timeline`, `_timeline-json`, `_timeline-attach` through the binary: main's fixture
//! payload and frame, malformed ext tolerance, and disabled engine reporting.

mod world;

use std::path::PathBuf;
use std::process::Output;

use serde_json::Value;
use tx_tests::{Cli, lists_verb};

fn fixtures() -> PathBuf {
    world::fixture_dir()
}

/// The fixture world's records in the state dir.
fn seed(cli: &Cli) -> Value {
    for record in world::records(&fixtures()) {
        let id = record["id"].as_str().unwrap();
        let path = tx_tests::record_path(cli, id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, record.to_string()).unwrap();
    }
    world::world(&fixtures())
}

fn utc(cli: &Cli, args: &[&str]) -> Output {
    cli.run(args, &[("TZ", "UTC")], "")
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn help_lists_timeline() {
    let cli = Cli::with_plugins(&["timeline"]);
    let help = cli.ok(&["help"]);
    for verb in [
        "timeline",
        "_timeline-resident",
        "_timeline-attach",
        "_timeline-json",
    ] {
        assert!(lists_verb(&help, verb), "{verb}: {help}");
    }
}

#[test]
fn timeline_json_matches_mains_fixture() {
    let cli = Cli::with_plugins(&["timeline", "engine-claude", "engine-codex"]);
    let world = seed(&cli);
    let now = world["now"].to_string();
    let out = stdout(&utc(
        &cli,
        &["_timeline-json", "--days", "1", "--now", &now],
    ));
    let ours: Value = serde_json::from_str(&out).unwrap();
    let main: Value = serde_json::from_str(&world::expected(&fixtures(), "timeline.json")).unwrap();
    assert_eq!(ours, main);
}

#[test]
fn timeline_snapshot_matches_mains_frame() {
    let cli = Cli::with_plugins(&["timeline", "engine-claude", "engine-codex"]);
    let world = seed(&cli);
    let now = world["now"].to_string();
    let args = [
        "timeline",
        "--snapshot",
        "--days",
        "1",
        "--last",
        "4h",
        "--cols",
        "120",
        "--rows",
        "40",
        "--now",
        &now,
    ];
    let out = stdout(&utc(&cli, &args));
    let main = world::expected(&fixtures(), "snapshot-120x40-4h.txt");
    assert_eq!(out, format!("{main}\n"));
}

/// The group names of a snapshot, top to bottom.
fn group_headers(cli: &Cli, now: &str) -> Vec<String> {
    let args = ["timeline", "--snapshot", "--last", "4h", "--now", now];
    stdout(&utc(cli, &args))
        .lines()
        .filter_map(|line| line.split_once(" (")?.0.split_whitespace().nth(1))
        .map(str::to_owned)
        .filter(|name| ["ALPHA", "BETA", "TX-SYSTEM"].contains(&name.as_str()))
        .collect()
}

#[test]
fn groups_start_in_todays_order_until_one_is_moved() {
    let cli = Cli::with_plugins(&["timeline", "engine-claude", "engine-codex"]);
    let now = seed(&cli)["now"].to_string();
    let data = cli.state().join("plugins/timeline");
    std::fs::create_dir_all(&data).unwrap();
    assert_eq!(group_headers(&cli, &now), ["BETA", "TX-SYSTEM", "ALPHA"]);

    std::fs::write(data.join("group-order.json"), r#"["alpha", "beta"]"#).unwrap();
    assert_eq!(group_headers(&cli, &now), ["ALPHA", "BETA", "TX-SYSTEM"]);

    std::fs::write(
        data.join("identity-default.json"),
        r#"{"order_of_groups": ["tx-system", "alpha", "beta"]}"#,
    )
    .unwrap();
    assert_eq!(group_headers(&cli, &now), ["TX-SYSTEM", "ALPHA", "BETA"]);
}

#[test]
fn a_disabled_engine_never_fails_the_view_and_health_reports_it() {
    let cli = Cli::with_plugins(&["timeline", "engine-claude", "engine-codex"]);
    seed(&cli);
    // The lead's engine plugin is disabled: core cannot ask it for the conversation.
    cli.write_yaml("plugins:\n  engine-claude: { enabled: false }\n");
    let out = stdout(&utc(
        &cli,
        &["_timeline-json", "--days", "1", "--now", "1791720000"],
    ));
    let payload: Value = serde_json::from_str(&out).unwrap();
    let lead = payload["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|lane| lane["id"] == "lead")
        .expect("the lane survives without its transcript");
    assert_eq!(lead["state"], "working");
    let snapshot = utc(&cli, &["timeline", "--snapshot", "--now", "1791720000"]);
    stdout(&snapshot);
    let health = cli.run(&["timeline", "health"], &[], "");
    assert_eq!(health.status.code(), Some(1));
    let text = String::from_utf8_lossy(&health.stdout);
    let line = text
        .lines()
        .find(|line| line.starts_with("lead\t"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(line.contains("0/0 transcripts"), "{line}");
    assert!(
        line.contains("conversation: engine claude is not enabled"),
        "{line}"
    );
    assert!(
        text.lines()
            .any(|line| line.starts_with("worker\t") && line.ends_with("1/1 transcripts\tok")),
        "{text}"
    );
}

#[test]
fn at_messages_tx_assistant_with_selected_lane_and_paste_protection() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["ui", "engine-claude", "assistant", "timeline"]);
    let assistant_def = cli.state().join("harness/agents/tx-assistant.md");
    std::fs::create_dir_all(assistant_def.parent().unwrap()).unwrap();
    std::fs::write(
        &assistant_def,
        "---\nname: tx-assistant\ndescription: stand-in assistant\ntools: [Read]\n---\nStand-in.\n",
    )
    .unwrap();
    let assistant_repo = cli.repository("assistant-home");
    cli.ok(&[
        "create",
        "tx-assistant",
        "--cwd",
        assistant_repo.to_str().unwrap(),
        "--engine",
        "fake",
        "--agent",
        "tx-assistant",
        "--tag",
        "tx-system",
        "--prompt",
        "start",
    ]);
    cli.create_fake("tailscale-fix");

    let command = format!(
        "{} {} timeline",
        tx_tests::tx_bin().display(),
        cli.arguments()
    );
    assert!(
        cli.tmux(&[
            "new-session",
            "-d",
            "-s",
            "TimelineTest",
            "-x",
            "140",
            "-y",
            "30",
            &command,
        ])
        .status
        .success()
    );
    let screen = || cli.tmux_out(&["capture-pane", "-p", "-t", "=TimelineTest:"]);
    assert!(
        cli.wait_for(10, || {
            let text = screen();
            text.contains("tailscale-fix") && text.contains("@ ask")
        }),
        "timeline never rendered: {}",
        screen()
    );

    // Cursor starts on tx-assistant (created first); move 2 rows down (`2j`) onto tailscale-fix.
    cli.tmux(&["send-keys", "-t", "=TimelineTest:", "2", "j", "@"]);
    assert!(
        cli.wait_for(5, || screen().contains("@tx-assistant (tailscale-fix)")),
        "assistant box never opened: {}",
        screen()
    );
    cli.tmux(&["set-buffer", "hey buddy\ncheck /q @j in this session"]);
    cli.tmux(&["paste-buffer", "-p", "-t", "=TimelineTest:"]);
    assert!(
        cli.wait_for(5, || screen()
            .contains("hey buddy check /q @j in this session")),
        "pasted text never landed in box: {}",
        screen()
    );
    cli.tmux(&["send-keys", "-t", "=TimelineTest:", "Enter"]);
    assert!(
        cli.wait_for(10, || screen()
            .contains("→ tx-assistant (tailscale-fix): sent")),
        "timeline never confirmed send: {}",
        screen()
    );

    let delivered = cli.wait_for(10, || {
        let pane = cli.tmux_out(&[
            "capture-pane",
            "-p",
            "-J",
            "-S",
            "-50",
            "-t",
            "=tx-assistant:",
        ]);
        pane.contains(
            "<from-user session=\"tailscale-fix\">hey buddy check /q @j in this session</from-user>",
        ) && !pane.contains("<tx-command-prompt")
    });
    assert!(
        delivered,
        "tx-assistant never received focused message: {}",
        cli.tmux_out(&[
            "capture-pane",
            "-p",
            "-J",
            "-S",
            "-50",
            "-t",
            "=tx-assistant:"
        ])
    );

    // `/` still opens search and `@` types literally into search.
    cli.tmux(&["send-keys", "-t", "=TimelineTest:", "/", "@"]);
    assert!(
        cli.wait_for(5, || screen().contains("search: @")),
        "search did not accept @: {}",
        screen()
    );
}

#[test]
fn usage_mistakes_exit_2() {
    let cli = Cli::with_plugins(&["timeline"]);
    for args in [
        &["timeline", "--last", "soon"][..],
        &["timeline", "--bogus"],
        &["timeline", "health", "x"],
        &["_timeline-json", "--snapshot"],
        &["_timeline-attach", "x"],
    ] {
        cli.fails(args, 2);
    }
}

#[test]
fn peek_m_and_shift_m_send_messages_to_the_focused_agent() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["ui", "timeline"]);
    let toggles = cli.dir.path().join("toggles");
    cli.write_yaml(&format!(
        "plugins:\n  ui: {{ settings: {{ voice: [sh, -c, 'echo toggle >> {}'] }} }}\n",
        toggles.display()
    ));
    let sid = cli.create_fake("worker");
    let focus_entry = serde_json::json!({
        "name": "worker",
        "sid": sid,
        "live": true,
        "state": "idle",
        "meta": ""
    })
    .to_string();
    assert!(
        cli.tmux(&["set-option", "-g", "@tx-timeline-focus", &focus_entry])
            .status
            .success()
    );

    let peek_command = format!(
        "{} {} timeline peek",
        tx_tests::tx_bin().display(),
        cli.arguments()
    );
    assert!(
        cli.tmux(&[
            "new-session",
            "-d",
            "-s",
            "Peek",
            "-x",
            "120",
            "-y",
            "30",
            &peek_command,
        ])
        .status
        .success()
    );

    let shows = |target: &str, text: &str| {
        let shown = cli.wait_for(10, || {
            cli.tmux_out(&["capture-pane", "-p", "-t", target])
                .contains(text)
        });
        assert!(
            shown,
            "{target} never showed {text:?}: {}",
            cli.tmux_out(&["capture-pane", "-p", "-t", target])
        );
    };
    let toggled = |times: usize| {
        cli.wait_for(5, || {
            std::fs::read_to_string(&toggles).is_ok_and(|runs| runs.lines().count() == times)
        })
    };

    // Seed visible text in the fake agent's pane (`sleep 600` prints nothing on its own) and wait
    // until peek captures and renders it.
    cli.tmux(&["send-keys", "-t", "=worker:", "-l", "worker-ready"]);
    shows("=Peek:", "worker-ready");

    // m opens the typed message drawer and delivers to worker.
    cli.tmux(&["send-keys", "-t", "=Peek:", "m"]);
    shows("=Peek:", "message worker");
    shows("=Peek:", "enter send · esc cancel");
    cli.tmux(&["send-keys", "-t", "=Peek:", "-l", "hello from peek"]);
    cli.tmux(&["send-keys", "-t", "=Peek:", "Enter"]);
    shows("=Peek:", "→ worker: sent");
    shows("=worker:", "hello from peek</from-user>");

    // M opens voice dictation, second M stops and bracketed paste auto-submits.
    cli.tmux(&["send-keys", "-t", "=Peek:", "M"]);
    shows("=Peek:", "M finish & send");
    assert!(toggled(1), "M did not start dictation");

    cli.tmux(&["send-keys", "-t", "=Peek:", "M"]);
    shows("=Peek:", "transcribing…");
    assert!(toggled(2), "second M did not stop dictation");

    cli.tmux(&["set-buffer", "voice from peek"]);
    cli.tmux(&["paste-buffer", "-p", "-t", "=Peek:"]);
    shows("=Peek:", "→ worker: sent");
    shows("=worker:", "voice from peek</from-user>");

    // Enter and i stay view-only (no live mode).
    cli.tmux(&["send-keys", "-t", "=Peek:", "Enter", "i", "should-not-send"]);
    cli.tmux(&["send-keys", "-t", "=Peek:", "q"]);
    let exited = cli.wait_for(5, || {
        !cli.tmux(&["has-session", "-t", "=Peek"]).status.success()
    });
    assert!(exited, "q did not quit peek");
    assert!(
        !cli.tmux_out(&["capture-pane", "-p", "-t", "=worker:"])
            .contains("should-not-send"),
        "Enter/i must not enter live mode"
    );
}

struct TimelineSession<'a> {
    cli: &'a Cli,
    name: &'static str,
}

impl<'a> TimelineSession<'a> {
    fn start_with_path(cli: &'a Cli, name: &'static str, path: Option<&str>) -> Self {
        let prefix = match path {
            Some(path) => format!("env PATH='{path}' "),
            None => String::new(),
        };
        let command = format!(
            "{prefix}{} {} timeline",
            tx_tests::tx_bin().display(),
            cli.arguments()
        );
        let started = cli.tmux(&[
            "new-session",
            "-d",
            "-s",
            name,
            "-x",
            "140",
            "-y",
            "30",
            &command,
        ]);
        assert!(started.status.success());
        let session = Self { cli, name };
        session.shows("d ^y kill");
        session
    }

    fn start(cli: &'a Cli, name: &'static str) -> Self {
        Self::start_with_path(cli, name, None)
    }

    fn screen(&self) -> String {
        self.cli
            .tmux_out(&["capture-pane", "-p", "-t", &format!("={}:", self.name)])
    }

    fn shows(&self, text: &str) {
        let shown = self.cli.wait_for(10, || self.screen().contains(text));
        assert!(shown, "timeline never showed {text:?}:\n{}", self.screen());
    }

    fn press(&self, key: &str) {
        self.cli
            .tmux(&["send-keys", "-t", &format!("={}:", self.name), key]);
    }

    fn paste(&self, text: &str) {
        self.cli.tmux(&["set-buffer", text]);
        self.cli
            .tmux(&["paste-buffer", "-p", "-t", &format!("={}:", self.name)]);
    }
}

#[test]
fn timeline_d_guards_assistant_ignores_paste_and_stops_local_agent_with_ctrl_y() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["timeline"]);
    cli.create_fake("worker");
    cli.create_fake("tx-assistant");

    let timeline = TimelineSession::start(&cli, "TlStop");
    timeline.shows("worker");
    timeline.shows("tx-assistant");

    // Navigate cursor to `worker` using `/` search so order is deterministic.
    timeline.press("/");
    timeline.press("worker");
    timeline.press("Enter");
    timeline.shows("worker");

    // Pasting text with `d` and `y` must not stop the lane.
    timeline.paste("hey buddy");
    timeline.press("d");
    timeline.shows("Kill \"worker\"? [ctrl-y/N]");
    timeline.press("y");
    assert_ne!(tx_tests::state_of(&cli, "worker"), "ended");

    // Pressing `d` then `Ctrl-Y` stops `worker` and keeps its record for respawn.
    timeline.press("d");
    timeline.shows("Kill \"worker\"? [ctrl-y/N]");
    timeline.press("C-y");
    assert!(
        cli.wait_for(10, || tx_tests::state_of(&cli, "worker") == "ended"),
        "worker was not stopped:\n{}",
        timeline.screen()
    );
    timeline.shows("Stopped \"worker\"");
    cli.ok(&["respawn", "worker"]);
    assert_ne!(tx_tests::state_of(&cli, "worker"), "ended");

    // Clear search and move to `tx-assistant`: `d` refuses and never arms.
    timeline.press("Escape");
    timeline.press("/");
    timeline.press("tx-assistant");
    timeline.press("Enter");
    timeline.press("d");
    timeline.shows("is guarded");
    timeline.press("C-y");
    assert_ne!(tx_tests::state_of(&cli, "tx-assistant"), "ended");
}

#[test]
fn timeline_d_stops_remote_agent_and_refuses_remote_assistant() {
    tx_tests::require_tmux!();
    tx_tests::require_python3!();
    let cli = Cli::with_plugins_and_fake_engine(&["timeline", "remote"]);
    cli.write_yaml("remotes:\n  rbox: { ssh: rbox.example }\n");
    cli.create_fake("local-anchor");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let epoch_ms = ((now - 600.0) * 1000.0) as i64;
    let remote_worker = serde_json::json!({
        "version": 2,
        "id": "rw1",
        "name": "rworker",
        "engine": "claude",
        "working_directory": "/repo",
        "roles": [],
        "state": "idle",
        "created_at": now - 300.0,
        "last_modified_at": now - 10.0,
        "tags": ["work"]
    });
    let remote_assistant = serde_json::json!({
        "version": 2,
        "id": "ra1",
        "name": "tx-assistant",
        "engine": "claude",
        "working_directory": "/repo",
        "roles": [],
        "definition": { "agent": "tx-assistant" },
        "state": "idle",
        "created_at": now - 300.0,
        "last_modified_at": now - 20.0,
        "tags": ["tx-system"]
    });
    let cache_dir = cli.state().join("remotes");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(
        cache_dir.join("rbox.json"),
        serde_json::json!({
            "host": "rbox",
            "ssh": "rbox.example",
            "fetched_at": now,
            "agents": [
                {
                    "host": "rbox",
                    "target": "rbox:rworker",
                    "remote_tag": "remote:rbox",
                    "agent": remote_worker,
                },
                {
                    "host": "rbox",
                    "target": "rbox:tx-assistant",
                    "remote_tag": "remote:rbox",
                    "agent": remote_assistant,
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        cache_dir.join("rbox-timeline.json"),
        serde_json::json!({
            "epoch_ms": epoch_ms,
            "t1": 10.0,
            "days": [],
            "groups": [
                { "k": "work", "color": "#ff8787" },
                { "k": "tx-system", "color": "#87afff" }
            ],
            "sessions": [
                {
                    "sid": "rw1",
                    "id": "rworker",
                    "g": "work",
                    "meta": "claude · idle · 1 msgs",
                    "blurb": "hi",
                    "state": "idle",
                    "sys": 0,
                    "live": 1,
                    "kill": null,
                    "a": 5.0,
                    "b": 10.0,
                    "segs": [[5.0, 10.0]],
                    "fsegs": [[5.0, 10.0]],
                    "ev": []
                },
                {
                    "sid": "ra1",
                    "id": "tx-assistant",
                    "g": "tx-system",
                    "meta": "claude · idle · 1 msgs",
                    "blurb": "hi",
                    "state": "idle",
                    "sys": 1,
                    "live": 1,
                    "kill": null,
                    "a": 5.0,
                    "b": 10.0,
                    "segs": [[5.0, 10.0]],
                    "fsegs": [[5.0, 10.0]],
                    "ev": []
                }
            ],
            "edges": []
        })
        .to_string(),
    )
    .unwrap();

    // Open a local proxy for `rbox:rworker` to verify it closes when stopped from timeline.
    cli.tmux_out(&["new-session", "-d", "-s", "rworker@rbox", "sleep", "60"]);
    for (option, value) in [
        ("@tx-view", "1"),
        ("@tx-view-kind", "remote"),
        ("@tx-remote-host", "rbox"),
        ("@tx-remote-agent", "rworker"),
        ("@tx-remote-agent-id", "rw1"),
    ] {
        cli.tmux_out(&["set-option", "-t", "=rworker@rbox:", option, value]);
    }

    let stops_file = cli.state().join("timeline-remote-stops");
    let path = cli.shim_path(&[(
        "ssh",
        &format!(
            r#"case "$*" in
  *"-O check"*|*tx_program=*) exit 1 ;;
  *show*) echo '{remote_worker}' ;;
  *stop*) echo "$*" >> '{}'; exit 0 ;;
esac"#,
            stops_file.display()
        ),
    )]);
    cli.tmux_out(&["set-environment", "-g", "PATH", &path]);

    let timeline = TimelineSession::start_with_path(&cli, "TlRemote", Some(&path));
    timeline.shows("rworker");

    // Remote tx-assistant is refused before SSH runs.
    timeline.press("/");
    timeline.press("rbox:tx-assistant");
    timeline.press("Enter");
    timeline.press("d");
    timeline.shows("is guarded");
    timeline.press("C-y");
    assert!(
        std::fs::read_to_string(&stops_file)
            .unwrap_or_default()
            .is_empty(),
        "guarded remote assistant triggered ssh stop"
    );

    // Remote worker stops on d then Ctrl-Y and closes its local proxy.
    timeline.press("Escape");
    timeline.press("/");
    timeline.press("rbox:rworker");
    timeline.press("Enter");
    timeline.press("d");
    timeline.shows("Kill \"rbox:rworker\"? [ctrl-y/N]");
    timeline.press("C-y");
    assert!(
        cli.wait_for(10, || {
            std::fs::read_to_string(&stops_file).is_ok_and(|content| content.contains("rw1"))
        }),
        "remote stop never ran:\n{}",
        timeline.screen()
    );
    assert!(
        cli.wait_for(10, || !cli
            .tmux(&["has-session", "-t", "=rworker@rbox"])
            .status
            .success()),
        "proxy session stayed open after timeline stop"
    );
    timeline.shows("Stopped \"rbox:rworker\"");
}
